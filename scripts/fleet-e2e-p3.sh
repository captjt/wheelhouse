# Fleet phase 3, end to end: sourced by scripts/fleet-e2e.sh once both stand-in
# hubs run as mbp (D-) and studio (S-). Pair them, follow read only, and break
# it every way docs/fleet.md names: a duplicate, a gap, a lost cursor, a
# journal started again, a fork, a skewed clock.
# shellcheck shell=bash

db() { sqlite3 "$t/$1/state/wheelhouse.db" "$2"; }
# Each strand a hub holds, with its length and head: what two hubs compare.
heads() { db "$1" "SELECT docket || ' ' || node || ' ' || MAX(seq) || ' ' || chain FROM entries GROUP BY docket, node ORDER BY docket, node"; }
# The memory ids a hub hands out.
handed() { db "$1" "SELECT id FROM memory WHERE expired_at IS NULL AND tier IN ('accepted', 'agent') ORDER BY id"; }
same_heads() { [ "$(heads mbp)" = "$(heads studio)" ]; }
status() { api "$(base "$1")/api/fleet" | jq -c '.fleet'; }
pass="correct horse battery staple"

# The studio's Rex is still one of mbp's Rex hosts, as it was before it ran
# its own hub (phase 1): mbp follows it until it hears the studio's is its own.
host_world() { # name [jq options] filter
  local h=$t/$1
  shift
  jq "$@" "$h/rex.json" >"$h/rex.tmp" && mv "$h/rex.tmp" "$h/rex.json"
}
# As a real Mac's Rex says it: its socket the only listener, its tailnet
# name only in its tailscale block.
host_world studio '.listeners = [{endpoint: "unix:///tmp/rex.sock", transport: "unix"}] | .tailscale = {state: "running", dns_name: "studio-rex.tail0.ts.net.", https: {state: "available", url: "https://studio-rex.tail0.ts.net"}}'
host_world mbp --arg h "$t/studio/home" '.hosts.studio = {home: $h, endpoints: ["https://Studio-Rex.tail0.ts.net/"], pasted: [], keys: [], focused: [], sessions: []}'
studio_host() { api "$(base mbp)/api/hosts" | jq -e '[.[] | select(.id == "rex:studio")] | length == 1'; }
stop mbp
start mbp || fail "mbp didn't start with the studio as a Rex host"
until_ "mbp doesn't follow the studio's Rex before the fleet" studio_host

step "mbp makes the fleet; its root key is sealed, and opens again elsewhere"
as mbp "$wh" fleet init --name "Test Macs" --node mbp --prefix D >"$t/init" || fail "wh fleet init: $(cat "$t/init")"
status mbp | jq -e '.in_fleet and .holds_root and .log >= 3 and (.root_backed_up | not)' >/dev/null || fail "after init: $(status mbp)"
[ "$(stat -f %Lp "$t/mbp/state/fleet/root.seed")" = 600 ] || fail "the root key's file isn't 600"
code=$(try -X POST "$(base mbp)/api/fleet/init" -d '{"name": "again"}')
[ "$code" = 400 ] || fail "a second init: $code"
# Adding a Mac is refused until the root key is backed up.
code=$(try -X POST "$(base mbp)/api/fleet/add/fetch" -d '{"node": "studio", "prefix": "S", "code": "whpair1.00000000000000000000000000000000.http://127.0.0.1:1"}')
[ "$code" = 400 ] && jq -e '.error | test("back the root key up first")' "$t/body" >/dev/null || fail "add before a backup: $code $(cat "$t/body")"
printf 'short\nshort\n' | as mbp "$wh" fleet backup-root "$t/root.backup" >/dev/null 2>&1 && fail "a short passphrase was taken"
printf '%s\n%s\n' "$pass" "$pass" | as mbp "$wh" fleet backup-root "$t/root.backup" >/dev/null || fail "wh fleet backup-root"
printf '%s\n' "wrong horse battery staple" | as studio "$wh" fleet restore-root "$t/root.backup" --check >/dev/null 2>&1 && fail "the wrong passphrase opened it"
printf '%s\n' "$pass" | as studio "$wh" fleet restore-root "$t/root.backup" --check | grep -q "It opens" || fail "the drill on the studio"
[ ! -e "$t/studio/state/fleet/root.seed" ] || fail "--check restored the key"
grep -q "$(jq -r .keyid "$t/root.backup")" <<<"$(status mbp | jq -r .root)" || fail "the backup isn't of this fleet's root key"
ok "init, backup-root, a drill on the studio; adding refused before the backup"

step "the studio joins: six words, compared by you, and a code"
api -X POST "$(base mbp)/api/settings" -d '{"fleet": {"serve": ["*"]}}' >/dev/null || fail "fleet.serve on mbp"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"serve": ["*"]}}' >/dev/null || fail "fleet.serve on studio"
code=$(try -X POST "$(base mbp)/api/settings" -d '{"fleet": {"serve": ["../x"]}}')
[ "$code" = 400 ] || fail "a bad fleet.serve pattern: $code"
as studio "$wh" fleet join --url "$(base studio)" >"$t/join" || fail "wh fleet join: $(cat "$t/join")"
pcode=$(grep -o 'whpair1\.[^ ]*' "$t/join" | head -1)
words=$(sed -n '/Read them from this screen/{n;n;p;}' "$t/join" | xargs)
[ "$(wc -w <<<"$words" | tr -d ' ')" = 6 ] || fail "six words: $(cat "$t/join")"
# Another code, or other words: nothing is added.
bad_code="whpair1.0123456789abcdef0123456789abcdef.$(base studio)"
as mbp "$wh" fleet add studio --prefix S --code "$bad_code" --fingerprint "$words" --url "$(base mbp)" >"$t/add" 2>&1 && fail "a wrong code added studio"
grep -q "isn't this Mac's pairing code" "$t/add" || fail "a wrong code: $(cat "$t/add")"
log_len=$(status mbp | jq .log)
as mbp "$wh" fleet add studio --prefix S --code "$pcode" --fingerprint "acorn adult agent album alert alley" --url "$(base mbp)" >"$t/add" 2>&1 && fail "the wrong words added studio"
grep -q "aren't the six words" "$t/add" || fail "the wrong words: $(cat "$t/add")"
[ "$(status mbp | jq .log)" = "$log_len" ] || fail "the wrong words wrote the fleet log"
# What fetches a Mac's keys never answers with the words: they're read off its screen.
api -X POST "$(base mbp)/api/fleet/add/fetch" -d "{\"node\": \"studio\", \"prefix\": \"S\", \"code\": \"$pcode\"}" >"$t/fetch" || fail "add/fetch: $(cat "$t/fetch")"
jq -e 'has("fingerprint") | not' "$t/fetch" >/dev/null || fail "add/fetch gave the words away: $(cat "$t/fetch")"
grep -qi "$(printf '%s' "$words" | cut -d' ' -f1)" "$t/fetch" && fail "add/fetch named a word: $(cat "$t/fetch")"
# A node or prefix that's taken.
as mbp "$wh" fleet add studio --prefix D --code "$pcode" --fingerprint "$words" --url "$(base mbp)" >/dev/null 2>&1 && fail "added studio as D"
as mbp "$wh" fleet add studio --prefix S --code "$pcode" --fingerprint "$words" --url "$(base mbp)" >"$t/add" || fail "wh fleet add: $(cat "$t/add")"
status studio | jq -e '.in_fleet and (.holds_root | not) and ([.nodes[].node] == ["mbp", "studio"])' >/dev/null || fail "the studio after add: $(status studio)"
status mbp | jq -e '[.keys[] | select(.node == "studio")] | length >= 6' >/dev/null || fail "studio's keys on the log: $(status mbp | jq -c .keys)"
# The root key is restored only where it can write the log: mbp orders it.
printf '%s\n' "$pass" | as studio "$wh" fleet restore-root "$t/root.backup" >"$t/restore" 2>&1 && fail "the root restored on the studio: $(cat "$t/restore")"
grep -q "mbp orders this fleet's log" "$t/restore" || fail "restore-root on the studio: $(cat "$t/restore")"
[ ! -e "$t/studio/state/fleet/root.seed" ] || fail "the studio wrote the root key"
# The code is spent.
code=$(try -X POST "$(base studio)/fleet/v1/pair/keys" -d '{}')
[ "$code" = 403 ] || fail "a spent pairing code answered: $code"
ok "the code and the words checked; studio is on the fleet log with its keys"

step "the studio's Rex is the studio's: mbp lets go of it, and stays off it after a restart"
# Each link of the chain, in turn, so a slow one is named: the studio names
# its Rex as its own once it's in the fleet (it reads its Rex); mbp hears it
# (its presence poll sees the studio's servers changed, and asks hello
# again); then mbp's hosts loop lets go.
rex_of() { db "$1" "SELECT node FROM fleet_servers WHERE runtime = 'rex' AND server = 'studio-rex.tail0.ts.net'"; }
until_ "the studio doesn't name its Rex as its own" sh -c "[ \"\$(sqlite3 $t/studio/state/wheelhouse.db \"SELECT node FROM fleet_servers WHERE runtime = 'rex' AND server = 'studio-rex.tail0.ts.net'\")\" = studio ]"
until_ "mbp doesn't hear the studio's Rex is the studio's (studio's own: $(rex_of studio))" sh -c "[ \"\$(sqlite3 $t/mbp/state/wheelhouse.db \"SELECT node FROM fleet_servers WHERE runtime = 'rex' AND server = 'studio-rex.tail0.ts.net'\")\" = studio ]"
until_ "mbp still follows the studio's Rex" sh -c "! curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/hosts | jq -e '.[] | select(.id == \"rex:studio\")'"
grep -q "stopped following Rex on studio: it's another Mac's in the fleet" "$t/mbp/hub.log" || fail "no reason said for letting go of the studio's Rex"
db mbp "SELECT node FROM fleet_servers WHERE runtime = 'rex' AND server = 'studio-rex.tail0.ts.net'" | grep -qx studio || fail "fleet_servers: $(db mbp 'SELECT * FROM fleet_servers')"
stop mbp
start mbp || fail "mbp didn't start again"
sleep 3
studio_host && fail "mbp followed the studio's Rex again after a restart"
ok "rex:studio let go of, said why, and kept off across a restart"

step "each follows the other, read only: heads and memories match"
as mbp env REX_BLOCK=block:agent-1 "$wh" remember --repo o/api "Keep the hub's lock short." >/dev/null || fail "a memory on mbp"
as studio env REX_BLOCK=block:agent-1 "$wh" remember --repo o/api "Pages are 500 entries." >/dev/null || fail "a memory on studio"
until_ "the heads don't match: $(diff <(heads mbp) <(heads studio) | head -5)" same_heads
until_ "the memories handed out don't match" sh -c "[ \"\$(sqlite3 $t/mbp/state/wheelhouse.db \"SELECT id FROM memory WHERE expired_at IS NULL AND tier IN ('accepted','agent') ORDER BY id\")\" = \"\$(sqlite3 $t/studio/state/wheelhouse.db \"SELECT id FROM memory WHERE expired_at IS NULL AND tier IN ('accepted','agent') ORDER BY id\")\" ]"
[ "$(handed mbp | wc -l | tr -d ' ')" -ge 2 ] || fail "memories: $(handed mbp)"
heads studio | grep -q '^D-1 mbp ' || fail "the studio doesn't hold D-1"
heads mbp | grep -q '^S-1 studio ' || fail "mbp doesn't hold S-1"
# A file attached on mbp comes with its docket.
printf 'a report, %s\n' "$t" >"$t/report.txt"
as mbp "$wh" attach "$t/report.txt" --docket D-1 >/dev/null || fail "attach on mbp"
digest=$(shasum -a 256 "$t/report.txt" | cut -d' ' -f1)
until_ "the studio didn't fetch the file attached to D-1" sh -c "[ \"\$(sqlite3 $t/studio/state/wheelhouse.db \"SELECT count(*) FROM blobs WHERE digest = '$digest'\")\" = 1 ]"
until_ "the heads don't match after the attach" same_heads
[ "$(db studio "SELECT COUNT(*) FROM fleet_files WHERE digest = '$digest' AND node = 'mbp' AND docket = 'D-1'")" = 1 ] || fail "the studio didn't note the file as it took the entry in"
as studio "$wh" verify >"$t/verify" 2>&1 || fail "verify on the studio, holding mbp's: $(cat "$t/verify")"
as mbp "$wh" verify >"$t/verify" 2>&1 || fail "verify on mbp, holding the studio's: $(cat "$t/verify")"
ok "$(heads mbp | wc -l | tr -d ' ') strands the same on both; $(handed mbp | wc -l | tr -d ' ') memories handed out on each; a file came with its docket"

. "$here/fleet-e2e-p4.sh"

step "serving more later: what was written meanwhile comes, though the cursor is past it"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"serve": ["memory:*"]}}' >/dev/null || fail "fleet.serve narrowed on the studio"
SN=$(api -X POST "$(base studio)/api/dockets" -d '{"title": "Not served yet"}' | jq -r .docket)
api -X POST "$(base studio)/api/dockets/$SN/note" -d '{"body": "while unserved"}' >/dev/null || fail "a note on $SN"
as studio env REX_BLOCK=block:agent-1 "$wh" remember --repo o/api "Served while $SN isn't." >/dev/null || fail "a memory on the studio"
until_ "mbp didn't get the studio's memory: $(diff <(heads mbp) <(heads studio | grep -v "^$SN ") | head -3)" sh -c "[ \"\$(sqlite3 $t/mbp/state/wheelhouse.db \"SELECT docket || ' ' || node || ' ' || MAX(seq) || ' ' || chain FROM entries GROUP BY docket, node ORDER BY docket, node\")\" = \"\$(sqlite3 $t/studio/state/wheelhouse.db \"SELECT docket || ' ' || node || ' ' || MAX(seq) || ' ' || chain FROM entries WHERE docket <> '$SN' GROUP BY docket, node ORDER BY docket, node\")\" ]"
heads mbp | grep -q "^$SN " && fail "mbp got $SN while it wasn't served"
had=$(db studio "SELECT COUNT(*) FROM entries WHERE docket = '$SN'")
code=$(try -X POST "$(base mbp)/api/dockets/$SN/note" -d '{"body": "to a docket not served"}')
[ "$code" -ge 400 ] && [ "$(db studio "SELECT COUNT(*) FROM entries WHERE docket = '$SN'")" = "$had" ] || fail "a note on $SN, not served, went in: $code $(cat "$t/body")"
code=$(try -X POST "$(base mbp)/api/messages" -d '{"to": "studio/me", "body": "to you, through a peer"}')
[ "$code" -ge 400 ] && jq -r .error "$t/body" | grep -q 'not "me"' || fail "a peer's message to me went in: $code $(cat "$t/body")"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"serve": ["*"]}}' >/dev/null || fail "fleet.serve widened on the studio"
until_ "mbp didn't get $SN once it was served: $(diff <(heads mbp) <(heads studio) | head -3)" same_heads
grep -q "fleet: studio serves other dockets now" "$t/mbp/hub.log" || fail "mbp didn't say why it compared"
ok "$SN kept back, then taken in from the inventory once served"

step "nothing on one writes the other's dockets; a note goes to it live, and is counted"
for path in "D-1/set" "D-1/intent" "D-1/hold"; do
  code=$(try -X POST "$(base studio)/api/dockets/$path" -d '{"title": "x", "text": "x", "reason": "x"}')
  [ "$code" -ge 400 ] || fail "the studio wrote $path: $code"
done
# Nor does it start an agent on its copy (T01): refused before its Rex is
# asked for anything, so no pane opens there and the task goes nowhere.
blocks() { jq '[.. | objects | select(has("block_id"))] | length' "$t/$1/rex.json"; }
b0=$(blocks studio)
code=$(try -X POST "$(base studio)/api/agents/start" -d "$(jq -nc --arg dir "$t/studio/code" '{cwd: $dir, docket: "D-1", prompt: "isolated test"}')")
[ "$(blocks studio)" = "$b0" ] && ! grep -q "isolated test" "$t/studio/rex.json" || fail "a refused start on D-1 reached the studio's Rex: $b0 -> $(blocks studio) panes ($code)"
[ "$code" = 400 ] && jq -e '.error | startswith("D-1 is written on mbp now, and this Mac holds a copy: start its agent on mbp")' "$t/body" >/dev/null || fail "a start on the studio's copy of D-1: $code $(cat "$t/body")"
code=$(try -X POST "$(base studio)/api/dockets/D-1/note" -d '{"body": "from the studio"}')
[ "$code" = 200 ] || fail "a live note to mbp: $code $(cat "$t/body")"
# Written by mbp's hub, as told: never signed by mbp's owner key, whoever wrote it.
api "$(base mbp)/api/dockets/D-1" | jq -e '[.entries[] | select(.kind == "note" and (.body | startswith("from the studio")))] | .[0] | .actor.type == "hub" and .data.by.type == "person" and (.body | endswith("(from you, on studio)"))' >/dev/null ||
  fail "mbp didn't write the note as its hub: $(api "$(base mbp)/api/dockets/D-1" | jq -c '[.entries[-1]]')"
as studio env REX_BLOCK=block:agent-1 "$wh" note D-1 "an agent's word" >/dev/null || fail "an agent's note to mbp"
api "$(base mbp)/api/dockets/D-1" | jq -e '[.entries[] | select(.kind == "note" and (.body | startswith("an agent")))] | .[0] | .actor.type == "hub" and .data.by == {type: "agent", app: "claude-code"}' >/dev/null ||
  fail "an agent's note came as someone else's: $(api "$(base mbp)/api/dockets/D-1" | jq -c '[.entries[-1]]')"
# A message to a pane on the studio comes from its hub, saying from whom; a pane that isn't there answers as one not served.
api -X POST "$(base mbp)/api/messages" -d '{"to": "studio/agent", "body": "from mbp"}' >/dev/null || fail "a message to studio/agent"
[ "$(db studio "SELECT from_addr || ' ' || from_block FROM messages WHERE body LIKE 'from mbp%'")" = "mbp/you fleet:mbp" ] || fail "the message on the studio: $(db studio "SELECT from_addr, body FROM messages ORDER BY id DESC LIMIT 1")"
for ghost in ghost nobody-here; do
  code=$(try -X POST "$(base mbp)/api/messages" -d "{\"to\": \"studio/$ghost\", \"body\": \"hello?\"}")
  [ "$code" -ge 400 ] && jq -e --arg g "$ghost" '.error == "studio refused /fleet/v1/messages: nothing at " + $g + " is served here"' "$t/body" >/dev/null || fail "a message to studio/$ghost: $code $(cat "$t/body")"
done
until_ "the studio doesn't see its note on D-1" same_heads
# mbp's panes are mbp's: the studio answers no prompt and types into no pane of D-1's.
for act in "approve:{\"record\": \"r\"}" "deny:{\"record\": \"r\"}" "pick:{\"action\": \"option\", \"n\": 1}" "send:{\"text\": \"hi\"}"; do
  code=$(try -X POST "$(base studio)/api/dockets/D-1/${act%%:*}" -d "${act#*:}")
  [ "$code" = 409 ] && jq -e '.error | test("^D-1 is [^:]+.s: its agents run there")' "$t/body" >/dev/null || fail "${act%%:*} on D-1 from the studio: $code $(cat "$t/body")"
done
stop mbp
code=$(try -X POST "$(base studio)/api/dockets/D-1/note" -d '{"body": "while asleep"}')
[ "$code" = 503 ] && jq -e '.error | test("^[^:]+ is asleep, or off the network")' "$t/body" >/dev/null || fail "a note while mbp is down: $code $(cat "$t/body")"
status studio | jq -e '.writes.by_outcome.sent >= 1 and .writes.by_outcome.asleep >= 1 and .writes.by_outcome.refused >= 1' >/dev/null || fail "the count: $(status studio | jq -c .writes)"
db studio "SELECT count(*) FROM entries WHERE node = 'studio' AND docket LIKE 'D-%'" | grep -qx 0 || fail "the studio wrote a D- entry"
start mbp || fail "mbp didn't start again"
ok "sets refused, an agent's start on D-1 refused with no pane, prompts and panes left to mbp, the note written by mbp, asleep said plainly; $(status studio | jq .writes.total) writes counted"

step "the studio's agents from mbp: shown, refused until the studio takes answers, then the same guards, on the record with who"
SD=$(api "$(base studio)/api/state" | jq -r '.agents[] | select(.block == "block:agent-1") | .docket')
case $SD in S-*) ;; *) fail "the studio's agent has no docket: $(api "$(base studio)/api/state" | jq -c .agents)" ;; esac
until_ "mbp doesn't hold $SD" sh -c "curl -fsS $(base mbp)/api/dockets/$SD >/dev/null"
at_ms=$(perl -MTime::HiRes=gettimeofday -MPOSIX=strftime -e 'my ($s,$u)=gettimeofday; printf "%s.%03dZ\n", strftime("%Y-%m-%dT%H:%M:%S", gmtime($s)), int($u/1000)' 2>/dev/null || date -u +%Y-%m-%dT%H:%M:%S.000Z)
host_world studio --arg at "$at_ms" '(.sessions[].windows[].blocks[] | select(.block_id == "block:agent-1") | .records) = [{state: "blocked", kind: "permission", app: "claude-code", msg: "Run cargo test?", updated_at: $at}]'
live_on_mbp() { api "$(base mbp)/api/state" | jq -c --arg d "$SD" '.dockets[] | select(.id == $d) | .live'; }
shows() { live_on_mbp | jq -e "$1" >/dev/null; }
# Served as by default (memory only), the studio's agents aren't the MacBook
# Pro's to see or answer, even from a Mac it takes answers from.
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"serve": ["memory:*"], "answer": ["mbp"]}}' >/dev/null || fail "the studio back to the default serve"
until_ "mbp doesn't hear the studio takes its answers" sh -c "curl -fsS $(base mbp)/api/fleet | jq -e '.fleet.peers[] | select(.node == \"studio\") | .takes_answers'"
sleep 1
[ "$(live_on_mbp)" = null ] || fail "mbp sees the studio's agent on $SD, not served: $(live_on_mbp)"
api "$(base mbp)/api/state" | jq -e '[.asks[] | select(.node == "studio")] == []' >/dev/null || fail "the studio's agents in mbp's asks: $(api "$(base mbp)/api/state" | jq -c .asks)"
code=$(try -X POST "$(base mbp)/api/dockets/$SD/approve" -d '{"record": "", "updated_at": "t", "msg": "Run cargo test?"}')
[ "$code" = 404 ] && jq -e --arg d "$SD" '.error == "studio: nothing at " + $d + " is served here"' "$t/body" >/dev/null || fail "an answer on an unserved docket: $code $(cat "$t/body")"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"serve": ["*"], "answer": []}}' >/dev/null || fail "the studio serving * again"
until_ "mbp doesn't show the studio's prompt: $(live_on_mbp)" shows '.state == "blocked" and .host == "studio" and .msg == "Run cargo test?" and (.answerable | not)'
api "$(base mbp)/api/state" | jq -e --arg d "$SD" '.asks | any(.docket == $d and .node == "studio" and .what == "blocked")' >/dev/null || fail "not in mbp's asks: $(api "$(base mbp)/api/state" | jq -c .asks)"
seen=$(live_on_mbp | jq -c '{record, updated_at: .since, msg, block}')
pressed() { jq -c '[.keys[]? | select(.block == "block:agent-1")]' "$t/studio/rex.json"; }
before=$(pressed)
code=$(try -X POST "$(base mbp)/api/dockets/$SD/approve" -d "$seen")
[ "$code" = 409 ] && jq -e '.error | test("To answer them here too, add mbp to fleet.answer in [^:]+.s settings$")' "$t/body" >/dev/null || fail "an approve before the studio takes answers: $code $(cat "$t/body")"
[ "$(pressed)" = "$before" ] || fail "a key went in before the studio took answers: $(pressed), was $before"
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"answer": ["mbp"]}}' >/dev/null || fail "fleet.answer on the studio"
grep -q "fleet: mbp may answer this Mac's prompts" "$t/studio/hub.log" || fail "the studio didn't say it takes answers"
until_ "mbp doesn't see it may answer: $(live_on_mbp)" shows '.answerable and .short'
status mbp | jq -e '.peers[] | select(.node == "studio") | .takes_answers and (.answers_here | not)' >/dev/null || fail "mbp's status: $(status mbp | jq -c .peers)"
status studio | jq -e '.answer == ["mbp"] and (.peers[] | select(.node == "mbp") | .answers_here)' >/dev/null || fail "the studio's status: $(status studio | jq -c '{answer, peers}')"
said=$(as mbp "$wh" fleet)
grep -q "takes this Mac's answers to its prompts; studio doesn't answer this Mac's" <<<"$said" || fail "wh fleet on mbp: $said"
# The pane's screen, read from mbp: text only, every escape sequence taken out.
host_world studio '(.sessions[].windows[].blocks[] | select(.block_id == "block:agent-1") | .screen) = "\u001b[31mred\u001b[0m\u001b]0;a title\u0007 ok\u001b[2J\u202e"'
api "$(base mbp)/api/dockets/$SD/screen" | jq -e '.text == "red ok"' >/dev/null || fail "the studio's screen on mbp: $(api "$(base mbp)/api/dockets/$SD/screen" | jq -c .text)"
# Seen before it was asked again: refused there, nothing pressed.
code=$(try -X POST "$(base mbp)/api/dockets/$SD/approve" -d "$(jq -c '.updated_at = "2020-01-01T00:00:00.000Z"' <<<"$seen")")
[ "$code" = 409 ] && jq -e '.error | startswith("studio: The prompt changed since you saw it")' "$t/body" >/dev/null || fail "a stale approve: $code $(cat "$t/body")"
code=$(try -X POST "$(base mbp)/api/dockets/$SD/approve" -d "$(jq -c '.msg = "Run cargo test?\u202e"' <<<"$seen")")
[ "$code" = 409 ] && jq -e '.error | test("characters in it that don.t show")' "$t/body" >/dev/null || fail "a hidden character: $code $(cat "$t/body")"
[ "$(pressed)" = "$before" ] || fail "a key went in for a stale prompt: $(pressed)"
# The one seen: pressed there, and on the studio's record by its hub, naming mbp.
code=$(try -X POST "$(base mbp)/api/dockets/$SD/approve" -d "$seen")
[ "$code" = 200 ] && jq -e '.answer == "approve" and .cleared' "$t/body" >/dev/null || fail "the approve from mbp: $code $(cat "$t/body")"
[ "$(pressed)" = "$(jq -c '. + [{block: "block:agent-1", keys: ["1"]}]' <<<"$before")" ] || fail "not one 1 on the studio: $(pressed), was $before"
api "$(base studio)/api/dockets/$SD" | jq -e '[.entries[] | select(.kind == "approval")] | length == 1 and (.[0] | .actor.type == "hub" and .data.decision == "approve" and .data.from == "fleet" and .data.node == "mbp" and .data.sent_by == {type: "person"} and .data.by == {type: "person"})' >/dev/null ||
  fail "the approval on the studio's record: $(api "$(base studio)/api/dockets/$SD" | jq -c '[.entries[] | select(.kind == "approval")]')"
grep -q "fleet: mbp answered a prompt on $SD (approve)" "$t/studio/hub.log" || fail "the studio didn't say who answered"
until_ "mbp still shows the prompt: $(live_on_mbp)" shows '.state != "blocked"'
# Typed into the studio's agent, on its record by its hub: never as the studio's owner.
code=$(try -X POST "$(base mbp)/api/dockets/$SD/send" -d '{"text": "from mbp: run lint too", "queue": true}')
[ "$code" = 200 ] || fail "a message from mbp to the studio's agent: $code $(cat "$t/body")"
jq -e '[.pasted[] | select(.block == "block:agent-1" and (.text | contains("from mbp: run lint too")))] | length == 1' "$t/studio/rex.json" >/dev/null || fail "not typed in on the studio"
api "$(base studio)/api/dockets/$SD" | jq -e '[.entries[] | select(.body == "from mbp: run lint too")] | length == 1 and (.[0] | .actor.type == "hub" and .data.via == "prompt" and .data.node == "mbp")' >/dev/null ||
  fail "the message on the studio's record: $(api "$(base studio)/api/dockets/$SD" | jq -c '[.entries[] | select(.body == "from mbp: run lint too")]')"
# No question waits: refused there.
code=$(try -X POST "$(base mbp)/api/dockets/$SD/pick" -d '{"action": "option", "n": 1}')
[ "$code" = 409 ] && jq -e '.error | test("^studio: The agent isn.t waiting on a question")' "$t/body" >/dev/null || fail "a pick with no question: $code $(cat "$t/body")"
[ "$(db mbp "SELECT COUNT(*) FROM fleet_writes WHERE via = 'answer' AND outcome = 'sent'")" = 2 ] || fail "answers counted: $(db mbp "SELECT kind, outcome FROM fleet_writes WHERE via = 'answer'")"
until_ "mbp doesn't hold the studio's answers: $(diff <(heads mbp) <(heads studio) | head -3)" same_heads
# Asked without a signature, the studio answers nothing.
code=$(try -X POST "$(base studio)/fleet/v1/answer" -d "{\"docket\": \"$SD\", \"action\": \"send\", \"text\": \"unsigned\"}")
[ "$code" = 401 ] || fail "an unsigned answer: $code $(cat "$t/body")"
# Asleep: said plainly, nothing queued, and its agents shown as last heard, greyed.
stop studio
code=$(try -X POST "$(base mbp)/api/dockets/$SD/deny" -d "$seen")
[ "$code" = 503 ] && jq -e '.error | test("^[^:]+ is asleep, or off the network \\(last heard [0-9]+ s ago\\): nothing was sent")' "$t/body" >/dev/null || fail "a deny while the studio is down: $code $(cat "$t/body")"
# What it last said stays, greyed, waiting on it: nothing to press.
until_ "mbp doesn't show the studio's agent as away: $(live_on_mbp)" shows '.away and .stale and (.answerable | not) and (.steer | not)'
start studio || fail "the studio didn't start again"
until_ "mbp doesn't show the studio's agent again" shows '(.away | not) and .state != null'
# Taken back: mbp refuses again, saying how.
api -X POST "$(base studio)/api/settings" -d '{"fleet": {"answer": []}}' >/dev/null || fail "fleet.answer emptied on the studio"
until_ "mbp still thinks it may answer: $(live_on_mbp)" shows '(.answerable | not) and (.steer | not)'
code=$(try -X POST "$(base mbp)/api/dockets/$SD/send" -d '{"text": "after"}')
[ "$code" = 409 ] && jq -e '.error | test("add mbp to fleet.answer")' "$t/body" >/dev/null || fail "a send once taken back: $code $(cat "$t/body")"
ok "$SD's prompt shown on mbp, refused until the studio took answers, a stale one refused there, approved and typed into by the studio's hub naming mbp; asleep said plainly; taken back"

. "$here/fleet-e2e-p5.sh"
. "$here/fleet-e2e-p6.sh"
. "$here/fleet-e2e-recap.sh"
. "$here/fleet-e2e-p7.sh"
. "$here/fleet-e2e-p8.sh"

step "a duplicate, a lost cursor, a journal started again: dropped, or repaired from the inventory"
for c in 0 999999999; do
  stop studio
  db studio "UPDATE fleet_peers SET cursor = $c WHERE node = 'mbp'"
  start studio || fail "the studio didn't start (cursor $c)"
  api -X POST "$(base mbp)/api/dockets/D-3/note" -d "{\"body\": \"after cursor $c\"}" >/dev/null
  until_ "heads after cursor $c: $(diff <(heads mbp) <(heads studio) | head -3)" same_heads
done
stop studio
db studio "UPDATE fleet_peers SET journal_id = 'another' WHERE node = 'mbp'"
start studio || fail "the studio didn't start (journal)"
api -X POST "$(base mbp)/api/dockets/D-3/note" -d '{"body": "after a new journal"}' >/dev/null
until_ "heads after a new journal" same_heads
grep -q "repairing from its inventory" "$t/studio/hub.log" || fail "no repair said"
status studio | jq -e '.halted == []' >/dev/null || fail "something stopped: $(status studio | jq -c .halted)"
ok "everything again from 0: duplicates dropped; a cursor past the end and a new journal: repaired"

step "a gap: a strand missing its last entries is filled from the peer"
stop studio
n=$(db studio "SELECT MAX(seq) FROM entries WHERE docket = 'D-1' AND node = 'mbp'")
db studio "DELETE FROM entries WHERE docket = 'D-1' AND node = 'mbp' AND seq > $((n - 2)); UPDATE dockets SET state = json_set(state, '$.fold', 0) WHERE id = 'D-1'"
start studio || fail "the studio didn't start (gap)"
api -X POST "$(base mbp)/api/dockets/D-1/note" -d '{"body": "past the gap"}' >/dev/null
until_ "D-1 after the gap: $(diff <(heads mbp) <(heads studio) | head -3)" same_heads
ok "D-1 had $((n - 2)) of $n: filled to $((n + 1))"

step "a fork: another entry where one is held stops that strand, and says so"
stop studio
last=$(db studio "SELECT MAX(seq) FROM entries WHERE docket = 'D-2' AND node = 'mbp'")
real=$(db studio "SELECT id FROM entries WHERE docket = 'D-2' AND node = 'mbp' AND seq = $last")
db studio "UPDATE entries SET id = 'sha256:$(printf '0%.0s' $(seq 64))' WHERE docket = 'D-2' AND node = 'mbp' AND seq = $last; UPDATE fleet_peers SET cursor = 0 WHERE node = 'mbp'"
start studio || fail "the studio didn't start (fork)"
until_ "the fork isn't seen" sh -c "curl -fsS $(base studio)/api/fleet | jq -e '.fleet.halted | any(.docket == \"D-2\")'"
api "$(base studio)/api/state" | jq -e --arg w "mbp's strand of D-2 forked at #$last" '.attention | any(.kind == "fleet-halted" and .text == $w)' >/dev/null ||
  fail "Attention: $(api "$(base studio)/api/state" | jq -c .attention)"
api -X POST "$(base mbp)/api/dockets/D-2/note" -d '{"body": "after the fork"}' >/dev/null
api -X POST "$(base mbp)/api/dockets/D-3/note" -d '{"body": "beside the fork"}' >/dev/null
until_ "D-3 isn't followed beside the fork" sh -c "[ \"\$(sqlite3 $t/mbp/state/wheelhouse.db \"SELECT MAX(seq) FROM entries WHERE docket = 'D-3'\")\" = \"\$(sqlite3 $t/studio/state/wheelhouse.db \"SELECT MAX(seq) FROM entries WHERE docket = 'D-3'\")\" ]"
[ "$(db studio "SELECT MAX(seq) FROM entries WHERE docket = 'D-2'")" = "$last" ] || fail "the forked strand moved"
# Put it back, and follow it again.
db studio "UPDATE entries SET id = '$real' WHERE docket = 'D-2' AND node = 'mbp' AND seq = $last"
as studio "$wh" fleet follow D-2 mbp >/dev/null || fail "wh fleet follow"
until_ "D-2 after following again" same_heads
ok "frozen at #$last, shown in Attention, the rest followed; repaired and followed again"

step "a fork in the fleet log: every pass fails, said in Attention, tried less and less often"
flast=$(db studio "SELECT MAX(seq) FROM entries WHERE docket = 'F-0' AND node = 'mbp'")
freal=$(db studio "SELECT id FROM entries WHERE docket = 'F-0' AND node = 'mbp' AND seq = $flast")
# Changed under the running hub (one that starts checks its own log first), then its changes sent again.
db studio "UPDATE entries SET id = 'sha256:$(printf '1%.0s' $(seq 64))' WHERE docket = 'F-0' AND node = 'mbp' AND seq = $flast"
broken() { api "$(base studio)/api/state" | jq -e '.attention | any(.kind == "fleet-log")' >/dev/null; }
for _ in $(seq 10); do
  broken && break
  db studio "UPDATE fleet_peers SET cursor = 0 WHERE node = 'mbp'"
  as studio "$wh" fleet sync >/dev/null 2>&1
  sleep 1
done
until_ "the fork in the fleet log isn't in Attention: $(api "$(base studio)/api/state" | jq -c .attention)" broken
api "$(base studio)/api/state" | jq -e '.attention | any(.kind == "fleet-log" and (.text | test("mbp.s fleet log isn.t this Mac.s at #")))' >/dev/null || fail "Attention: $(api "$(base studio)/api/state" | jq -c .attention)"
[ "$(db studio "SELECT COUNT(*) FROM fleet_halted WHERE docket = 'F-0'")" = 0 ] || fail "the fleet log was stopped"
fails() { status studio | jq '.peers[] | select(.node == "mbp") | .failures'; }
f0=$(fails)
sleep 12
f1=$(fails)
[ $((f1 - f0)) -le 5 ] || fail "a broken fleet log was tried $((f1 - f0)) times in 12 s: its wait doesn't grow"
# Put it back: followed again, and Attention clears.
db studio "UPDATE entries SET id = '$freal' WHERE docket = 'F-0' AND node = 'mbp' AND seq = $flast"
as studio "$wh" fleet sync >/dev/null 2>&1
until_ "the fleet log isn't followed again once put back" sh -c "! curl -fsS $(base studio)/api/state | jq -e '.attention | any(.kind == \"fleet-log\")' >/dev/null"
api -X POST "$(base mbp)/api/dockets/D-3/note" -d '{"body": "after the log is whole"}' >/dev/null
until_ "D-3 after the fleet log is whole" same_heads
ok "refused every pass, $((f1 - f0)) tries in 12 s, never stopped; whole again, followed on"

step "an entry too big stops its own strand, not the rest"
stop studio
next=$(( $(db studio "SELECT MAX(seq) FROM entries WHERE docket = 'S-1' AND node = 'studio'") + 1 ))
hex64=$(printf 'a%.0s' $(seq 64))
db studio "UPDATE entries_journal SET n = n + 1; INSERT INTO entries (docket, node, seq, id, chain, kind, at, keyid, envelope, journal) VALUES ('S-1', 'studio', $next, 'sha256:$hex64', '$hex64', 'note', '2026-12-10T00:00:00Z', 'k', printf('%.300000c', 'x'), (SELECT n FROM entries_journal))"
start studio || fail "the studio didn't start (a big entry)"
until_ "mbp didn't stop S-1 at the big entry" sh -c "curl -fsS $(base mbp)/api/fleet | jq -e '.fleet.halted | any(.docket == \"S-1\")'"
api "$(base mbp)/api/state" | jq -e --arg w "studio's strand of S-1 stopped at #$next" '.attention | any(.kind == "fleet-halted" and (.text | startswith($w)) and (.text | test("300000 bytes")))' >/dev/null ||
  fail "Attention: $(api "$(base mbp)/api/state" | jq -c .attention)"
api -X POST "$(base studio)/api/dockets/S-2/note" -d '{"body": "beside the big entry"}' >/dev/null || fail "a note on S-2"
until_ "S-2 isn't followed beside the big entry" sh -c "[ \"\$(sqlite3 $t/mbp/state/wheelhouse.db \"SELECT MAX(seq) FROM entries WHERE docket = 'S-2'\")\" = \"\$(sqlite3 $t/studio/state/wheelhouse.db \"SELECT MAX(seq) FROM entries WHERE docket = 'S-2'\")\" ]"
code=$(try -X POST "$(base studio)/api/dockets/S-2/note" -d "{\"body\": \"$(printf 'y%.0s' $(seq 270000))\"}")
[ "$code" -ge 400 ] && jq -e '.error | test("at most 256 KB")' "$t/body" >/dev/null || fail "a 270 KB note was written: $code $(head -c 200 "$t/body")"
stop studio
db studio "DELETE FROM entries WHERE docket = 'S-1' AND node = 'studio' AND seq = $next"
start studio || fail "the studio didn't start again"
as mbp "$wh" fleet follow S-1 studio >/dev/null || fail "wh fleet follow S-1"
until_ "S-1 after following again" same_heads
ok "S-1 stopped at #$next, said why; S-2 followed; a note that big refused where it's written"

step "a clock 7 minutes off: requests refused, said in Attention, nothing lost"
stop studio
(exec_as=1 as studio env WH_FLEET_CLOCK_MS=420000 "$wh" serve) >>"$t/studio/hub.log" 2>&1 &
pids+=("$!")
printf '%s' "$!" >"$t/studio/pid"
until_ "the skewed studio didn't start" api "$(base studio)/api/state"
api -X POST "$(base mbp)/api/fleet/sync" -d '{}' >/dev/null
until_ "mbp doesn't say the studio's clock is off" sh -c "curl -fsS $(base mbp)/api/state | jq -e '.attention | any(.kind == \"fleet-skew\" and .text == \"studio\\u0027s clock is 7 min ahead\")'"
until_ "the studio doesn't say mbp's clock is off" sh -c "curl -fsS $(base studio)/api/state | jq -e '.attention | any(.kind == \"fleet-skew\" and .text == \"mbp\\u0027s clock is 7 min behind\")'"
api -X POST "$(base mbp)/api/dockets/D-3/note" -d '{"body": "while the clocks are off"}' >/dev/null
sleep 2
same_heads && fail "the skewed studio was followed"
stop studio
start studio || fail "the studio didn't start with its clock back"
until_ "heads after the clock is back" same_heads
until_ "skew still shown" sh -c "! curl -fsS $(base studio)/api/state | jq -e '.attention | any(.kind == \"fleet-skew\")'"
ok "refused both ways with the skew said; caught up once the clock is right"

step "requests that aren't a peer's are refused"
for p in hello changes inventory "strands/D-1/mbp" "blobs/$(printf '0%.0s' $(seq 64))"; do
  code=$(try "$(base mbp)/fleet/v1/$p")
  [ "$code" = 401 ] || fail "unsigned /fleet/v1/$p: $code"
done
code=$(try -X POST "$(base mbp)/fleet/v1/messages" -d '{"kind": "note", "docket": "D-1", "body": "x"}')
[ "$code" = 401 ] || fail "an unsigned note: $code"
ok "unsigned: 401 on every route"

step "after leaving, each store verifies alone"
as studio "$wh" fleet leave --drop >"$t/leave" || fail "wh fleet leave: $(cat "$t/leave")"
db studio "SELECT count(*) FROM entries WHERE docket LIKE 'D-%'" | grep -qx 0 || fail "the studio still holds D- entries"
as studio "$wh" verify >"$t/verify" 2>&1 || fail "verify on the studio after leaving: $(cat "$t/verify")"
as mbp "$wh" fleet leave >/dev/null || fail "mbp leaving"
as mbp "$wh" verify >"$t/verify" 2>&1 || fail "verify on mbp after leaving: $(cat "$t/verify")"
ok "$(cat "$t/leave" | grep -o '[0-9]* entries' | head -1) dropped on the studio; both verify"
