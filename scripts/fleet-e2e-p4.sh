# Fleet phase 4, end to end: sourced by scripts/fleet-e2e-p3.sh once mbp (D-)
# and studio (S-) follow each other. Memory from either Mac: each writes its
# own memory docket and recalls the other's, labelled with where it came
# from; a version written on one Mac retires the other's, whichever comes
# first; two versions written apart are both handed out, as a conflict on
# both, until a person keeps one.
# shellcheck shell=bash

# Remember as the pane's agent (or, with no block, as you): the new id.
mem() { # hub body [replaces]
  local b
  b=$(jq -nc --arg body "$2" --arg r "${3:-}" '{repo: "o/api", body: $body, type: "gotcha", block: "block:agent-1"} + (if $r == "" then {} else {replaces: $r} end)')
  api -X POST "$(base "$1")/api/memory" -d "$b" | jq -r .id
}
recall() { # hub query
  api -X POST "$(base "$1")/api/memory/recall" -d "$(jq -nc --arg q "$2" '{repo: "o/api", query: $q, mode: "index"}')" | jq -r .text
}
row() { db "$1" "SELECT COALESCE(expired_at, 'live') || ' ' || COALESCE(replaced_by, '-') || ' ' || COALESCE(conflict, '-') FROM memory WHERE id = '$2'"; }
mem_dockets() { db "$1" "SELECT DISTINCT docket FROM memory WHERE node = '$1' ORDER BY docket"; }
conflicts() { api "$(base "$1")/api/state" | jq '[.attention[] | select(.kind == "memory-conflict")] | length'; }

step "memory from either Mac: each writes its own docket, and recalls the other's, labelled"
M=$(mem mbp "Release builds are signed on the Studio.")
S=$(mem studio "Fixture data lives in tests/fixtures, one folder per service.")
[ -n "$M" ] && [ -n "$S" ] || fail "remember: $M $S"
until_ "the heads don't match after both remembered: $(diff <(heads mbp) <(heads studio) | head -3)" same_heads
mem_dockets mbp | grep -qv '^D-' && fail "mbp's memories on another Mac's docket: $(mem_dockets mbp)"
mem_dockets studio | grep -qv '^S-' && fail "the studio's memories on another Mac's docket: $(mem_dockets studio)"
recall studio "release builds signed" | grep -q "Release builds are signed.*, mbp, agent)" || fail "the studio's recall of mbp's: $(recall studio 'release builds signed')"
recall mbp "fixture data folder" | grep -q "Fixture data lives.*, studio, agent)" || fail "mbp's recall of the studio's: $(recall mbp 'fixture data folder')"
ok "mbp's on $(mem_dockets mbp | tr '\n' ' '), the studio's on $(mem_dockets studio | tr '\n' ' '); each recalls the other's with its Mac and signer"

step "a version written on the other Mac retires its parent, whichever comes first"
R=$(mem studio "Release builds are signed on the Studio, from a tag." "$M")
until_ "the heads don't match after the replacement" same_heads
for h in mbp studio; do
  row "$h" "$M" | grep -q "^[^l].* $R -$" || fail "$h: $M isn't retired by $R: $(row "$h" "$M")"
  row "$h" "$R" | grep -q '^live - -$' || fail "$h: $R isn't live: $(row "$h" "$R")"
done
# The studio takes the parent in again after its new version: mbp's entry
# dropped from its copy (the last on its strand), its memory made again from
# what's left, then the strand's gap filled from mbp.
MD=$(db studio "SELECT docket FROM memory WHERE id = '$M'")
last=$(db studio "SELECT id FROM entries WHERE docket = '$MD' AND node = 'mbp' ORDER BY seq DESC LIMIT 1")
[ "$last" = "$M" ] || fail "$M isn't the last on $MD's strand ($last)"
stop studio
db studio "DELETE FROM entries WHERE id = '$M'; UPDATE dockets SET state = json_set(state, '$.fold', 0) WHERE id = '$MD'; UPDATE meta SET v = 'stale' WHERE k = 'memory.version'; UPDATE fleet_peers SET cursor = 0 WHERE node = 'mbp'"
start studio || fail "the studio didn't start without $M"
until_ "the studio didn't take $M in again: $(diff <(heads mbp) <(heads studio) | head -3) $(status studio)" same_heads
row studio "$M" | grep -q "^[^l].* $R -$" || fail "the studio: $M, coming after $R, isn't retired by it: $(row studio "$M")"
row studio "$R" | grep -q '^live - -$' || fail "the studio: $R: $(row studio "$R")"
grep -q "memory: rebuilt from" "$t/studio/hub.log" || fail "the studio didn't make its memory again from the record"
ok "$R retires $M on both, and on the studio when $M came after it"

step "the studio's agent forgets mbp's memory: written on the studio, followed on mbp"
F=$(db mbp "SELECT id FROM memory WHERE node = 'mbp' AND body = 'Keep the hub''s lock short.'")
[ -n "$F" ] || fail "no memory of mbp's to forget"
api -X POST "$(base studio)/api/memory/forget" -d "{\"id\": \"$F\", \"block\": \"block:agent-1\", \"why\": \"kept elsewhere\"}" | jq -e '.docket | startswith("S-")' >/dev/null || fail "the forget wasn't on the studio's docket"
until_ "mbp still hands out $F" sh -c "[ \"\$(sqlite3 $t/mbp/state/wheelhouse.db \"SELECT expired_at IS NOT NULL FROM memory WHERE id = '$F'\")\" = 1 ]"
[ "$(db studio "SELECT COUNT(*) FROM fleet_writes")" = 0 ] || fail "the studio tried to write mbp's docket: $(db studio 'SELECT * FROM fleet_writes')"
ok "forgotten on both, from an entry on the studio's own docket"

step "two versions written apart: a conflict on both, until a person keeps one"
N=$(mem mbp "Logs rotate daily.")
until_ "the studio doesn't hold $N" sh -c "[ -n \"\$(sqlite3 $t/studio/state/wheelhouse.db \"SELECT id FROM memory WHERE id = '$N'\")\" ]"
stop studio
N1=$(mem mbp "Logs rotate daily, kept for a week." "$N")
stop mbp
start studio || fail "the studio didn't start alone"
N2=$(mem studio "Logs rotate hourly on the Studio." "$N")
start mbp || fail "mbp didn't start again"
until_ "the heads don't match after the conflict: $(diff <(heads mbp) <(heads studio) | head -3)" same_heads
for h in mbp studio; do
  row "$h" "$N1" | grep -q "^live - $N$" || fail "$h: $N1: $(row "$h" "$N1")"
  row "$h" "$N2" | grep -q "^live - $N$" || fail "$h: $N2: $(row "$h" "$N2")"
  until_ "$h doesn't show the conflict: $(api "$(base "$h")/api/state" | jq -c .attention)" sh -c "[ \"\$(curl -fsS -H 'x-wheelhouse: 1' $(base "$h")/api/state | jq '[.attention[] | select(.kind == \"memory-conflict\")] | length')\" = 1 ]"
  text=$(recall "$h" "logs rotate")
  for want in "kept for a week.*, mbp, agent, one of two live versions" "hourly on the Studio.*, studio, agent, one of two live versions"; do
    echo "$text" | grep -q "$want" || fail "$h doesn't hand out both, labelled ($want): $text"
  done
done
# An agent can't settle it; you can, on either Mac.
code=$(try -X POST "$(base studio)/api/memory/keep" -d "{\"id\": \"$N2\", \"block\": \"block:agent-1\"}")
[ "$code" = 403 ] || fail "an agent kept one: $code $(cat "$t/body")"
api -X POST "$(base studio)/api/memory/keep" -d "{\"id\": \"$N2\"}" | jq -e '.did == "kept"' >/dev/null || fail "keep on the studio"
until_ "the heads don't match after keep" same_heads
for h in mbp studio; do
  row "$h" "$N2" | grep -q '^live - -$' || fail "$h: $N2 after keep: $(row "$h" "$N2")"
  row "$h" "$N1" | grep -q '^live' && fail "$h: $N1 still live after keep"
  [ "$(conflicts "$h")" = 0 ] || fail "$h still shows a conflict"
done
[ "$(db studio "SELECT COUNT(*) FROM fleet_writes")" = 0 ] || fail "keep tried to write mbp's docket"
ok "$N1 and $N2 both handed out and in the Inbox on both; kept on the studio, settled on both"
