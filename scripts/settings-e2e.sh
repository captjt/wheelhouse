#!/bin/bash
# Settings live watch, compare-and-set, parse guard, history, and lock budget,
# end to end on a scratch hub with stand-ins. Nothing touches ~/.config, Rex,
# Herdr, GitHub, or Linear.
#
#   scripts/settings-e2e.sh           # exits non-zero on the first failure
#   KEEP=1 scripts/settings-e2e.sh    # leaves the temp dir behind
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(mktemp -d)
port=${PORT:-7638}
base="http://127.0.0.1:$port"
hub=""
sse_pid=""
sock=""
cleanup() {
  [ -n "$sse_pid" ] && kill "$sse_pid" 2>/dev/null || true
  [ -n "$hub" ] && kill "$hub" 2>/dev/null || true
  wait 2>/dev/null || true
  [ -n "$sock" ] && rm -f "$sock"
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t"; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$1"; }
ok() { printf '   ok: %s\n' "$1"; }
fail() {
  printf '\nFAIL: %s\n' "$1" >&2
  [ -f "$t/hub.log" ] && { printf '\nthe hub log:\n' >&2; tail -n 60 "$t/hub.log" >&2; }
  [ -f "$t/events.jsonl" ] && { printf '\nsettings events:\n' >&2; cat "$t/events.jsonl" >&2; }
  exit 1
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml" # scripts/e2e.sh builds once
wh="$root/target/release/wh"

mkdir -p "$t/home" "$t/cfg" "$t/state" "$t/repo/.git"
at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
jq -n --arg home "$t/home" --arg r "$t/repo" --arg at "$at" '{home: $home, pasted: [], keys: [], focused: [], sessions: [
  {session_id: "session:api", label: "api", windows: [{window_id: "window:1", label: "work",
    blocks: [{block_id: "block:b1", label: "builder", cwd: $r, process: "claude", records: [{state: "idle", app: "claude-code", updated_at: $at}]}]}]}]}' >"$t/rex.json"
jq -n '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0}' >"$t/hc.json"

cat >"$t/cfg/review.lua" <<LUA
return {
  repos = { ["acme/api"] = { checkout = "$t/repo", notes = "from lua" } },
  max_rounds = 3,
  post = "ask",
}
LUA

sock=$(mktemp -u /tmp/wh-set.XXXX).sock
export HOME="$t/home" USER=you WH_STATE="$t/state" WH_SOCKET="$sock" WH_HTTP="127.0.0.1:$port" \
  WH_CONFIG="$t/cfg" WH_SETTINGS="$t/cfg/settings.json" \
  WH_REVIEW_CONFIG="$t/cfg/review.lua" WH_BUILD_CONFIG="$t/cfg/build.lua" \
  WH_BUILD_DATA="$t/build" WH_REVIEW_DATA="$t/review" \
  WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_REX="$here/fake-rex" WH_WORLD="$t/rex.json" \
  WH_HC="$here/fake-hc" WH_HC_WORLD="$t/hc.json" WH_HERDR_APP="$here/fake-herdr-app"
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_RUNTIME

api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }

"$wh" serve >>"$t/hub.log" 2>&1 &
hub=$!
for _ in $(seq 60); do api "$base/api/state" >/dev/null 2>&1 && break; sleep 0.2; done
api "$base/api/state" >/dev/null 2>&1 || fail "the hub didn't start"

# Start an SSE listener capturing `settings` events with arrival timestamps.
: >"$t/events.jsonl"
python3 -u - "$base/api/events" "$t/events.jsonl" "$t/sse.ready" <<'PY' &
import json, sys, time, urllib.request
url, out_path, ready_path = sys.argv[1], sys.argv[2], sys.argv[3]
req = urllib.request.Request(url, headers={"Accept": "text/event-stream"})
with urllib.request.urlopen(req, timeout=120) as resp:
    event_name = None
    for raw in resp:
        line = raw.decode("utf-8", "replace").rstrip("\r\n")
        if line.startswith("event:"):
            event_name = line[6:].strip()
            if event_name == "hello":
                open(ready_path, "w").write("ok\n")
        elif line.startswith("data:"):
            data = line[5:].strip()
            if event_name == "hello":
                event_name = None
                continue
            try:
                obj = json.loads(data)
            except Exception:
                continue
            if obj.get("type") == "settings":
                obj["_at_ms"] = int(time.time() * 1000)
                with open(out_path, "a") as f:
                    f.write(json.dumps(obj) + "\n")
                    f.flush()
PY
sse_pid=$!
for _ in $(seq 50); do [ -f "$t/sse.ready" ] && break; sleep 0.1; done
[ -f "$t/sse.ready" ] || fail "SSE stream never sent hello"
# Let the watcher finish its baseline snapshot.
sleep 0.3

ev_count() { wc -l <"$t/events.jsonl" | tr -d ' '; }
wait_event() { # prev_count jq_filter max_ms
  local prev=$1 filt=$2 max_ms=${3:-2000} start now elapsed line
  start=$(now_ms)
  while true; do
    line=$(tail -n +$((prev + 1)) "$t/events.jsonl" | jq -c "select($filt)" 2>/dev/null | head -n 1 || true)
    if [ -n "$line" ]; then
      printf '%s\n' "$line"
      return 0
    fi
    now=$(now_ms)
    elapsed=$((now - start))
    [ "$elapsed" -ge "$max_ms" ] && return 1
    sleep 0.05
  done
}

# --- 1. Hand-edit settings.json -> settings event in < 2 s --------------------
step "hand-edit settings.json sends settings event in < 2 s"
prev=$(ev_count)
t0=$(now_ms)
printf '{\n  "review": {\n    "max_rounds": 5\n  }\n}\n' >"$t/cfg/settings.json.tmp"
mv "$t/cfg/settings.json.tmp" "$t/cfg/settings.json"
ev=$(wait_event "$prev" '.changed | index("review.max_rounds")' 2000) || fail "no settings event for hand-edit within 2 s"
at_ms=$(jq -r '._at_ms' <<<"$ev")
lat=$((at_ms - t0))
[ "$lat" -lt 2000 ] || fail "hand-edit event took ${lat}ms (>= 2000ms)"
api "$base/api/settings/schema" | jq -e '.settings[] | select(.key == "review.max_rounds") | (.value == 5 and .source == "settings")' >/dev/null || fail "schema didn't reflect hand-edit"
api "$base/api/settings" | jq -e '.review.config.max_rounds == 5' >/dev/null || fail "GET /api/settings cache didn't reload"
ok "settings event arrived in ${lat} ms naming review.max_rounds; schema and view updated"

# --- 2. Hand-edit guide doc and review.lua ------------------------------------
step "hand-edit guide doc and review.lua send settings events"
sleep 0.25
prev=$(ev_count)
mkdir -p "$t/cfg/guides"
printf '# Team rules\n\nKeep PRs small.\n' >"$t/cfg/guides/team-rules.md"
wait_event "$prev" '.changed | index("doc:guide/team-rules.md")' 2000 >/dev/null || fail "no settings event for guide file"
sleep 0.25
prev=$(ev_count)
printf '\n-- updated\n' >>"$t/cfg/review.lua"
wait_event "$prev" '.changed | index("file:review.lua")' 2000 >/dev/null || fail "no settings event for review.lua"
ok "guide edit emitted doc:guide/team-rules.md; review.lua edit emitted file:review.lua"

# --- 3. Two racing curl saves with the same expect: exactly one 409 -----------
step "two racing curl saves with the same expect: exactly one 200 and one 409"
sleep 0.25
prev=$(ev_count)
curl -sS -o "$t/race1.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings" -d '{"review":{"max_rounds":6},"expect":{"review.max_rounds":5}}' >"$t/race1.code" &
p1=$!
curl -sS -o "$t/race2.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings" -d '{"review":{"max_rounds":7},"expect":{"review.max_rounds":5}}' >"$t/race2.code" &
p2=$!
wait "$p1" "$p2"
c1=$(cat "$t/race1.code") c2=$(cat "$t/race2.code")
if [ "$c1" = 200 ] && [ "$c2" = 409 ]; then
  win="$t/race1.json" lose="$t/race2.json"
elif [ "$c1" = 409 ] && [ "$c2" = 200 ]; then
  win="$t/race2.json" lose="$t/race1.json"
else
  fail "expected one 200 and one 409, got $c1 and $c2 (r1=$(cat "$t/race1.json"), r2=$(cat "$t/race2.json"))"
fi
won_val=$(jq -r '.review.config.max_rounds' "$win")
jq -e --argjson w "$won_val" '.conflicts[0].key == "review.max_rounds" and .conflicts[0].now == $w and (.version | type == "number")' "$lose" >/dev/null || fail "409 payload wrong: $(cat "$lose")"
wait_event "$prev" '.changed | index("review.max_rounds")' 1500 >/dev/null || fail "winning save didn't send settings event"
# Watcher must stay quiet after API save (no duplicate event over two poll cycles).
after_win=$(ev_count)
sleep 1.2
[ "$(ev_count)" = "$after_win" ] || fail "watcher emitted duplicate event after API save: $(tail -n +$((after_win + 1)) "$t/events.jsonl")"
ok "racing saves produced 200 (max_rounds=$won_val) and 409 with now=$won_val; watcher stayed quiet"

# --- 4. Pausing Build sends the settings event (both endpoints) ---------------
step "pausing Build via /api/build/settings and /api/settings sends one event each"
prev=$(ev_count)
api -X POST "$base/api/build/settings" -d '{"paused":true}' >/dev/null
wait_event "$prev" '.changed | index("build.paused")' 1500 >/dev/null || fail "no settings event from /api/build/settings"
api "$base/api/settings/schema" | jq -e '.settings[] | select(.key == "build.paused") | (.value == true and .source == "db")' >/dev/null || fail "schema build.paused != true"
sleep 0.25
prev=$(ev_count)
api -X POST "$base/api/settings" -d '{"build":{"paused":false},"expect":{"build.paused":true}}' >/dev/null
wait_event "$prev" '.changed | index("build.paused")' 1500 >/dev/null || fail "no settings event from POST /api/settings build.paused"
api "$base/api/settings/schema" | jq -e '.settings[] | select(.key == "build.paused") | (.value == false and .source == "db")' >/dev/null || fail "schema build.paused != false"
ok "both /api/build/settings and /api/settings updated build.paused and sent one settings event each"

# --- 5. Broken JSON: 422, file untouched, broken event after retry, recovery --
step "broken settings.json: 422, file untouched, broken event, then recovery"
sleep 0.25
prev=$(ev_count)
printf '{\n  "review": {\n    "max_rounds": 4\n  }\n  "build": {}\n}\n' >"$t/cfg/settings.json"
broken_before=$(cat "$t/cfg/settings.json")
ev=$(wait_event "$prev" '.broken != null and (.changed | index("file:settings.json"))' 2500) || fail "watcher didn't emit broken settings event after retry"
jq -e '.broken.line == 5 and .broken.column >= 1' <<<"$ev" >/dev/null || fail "broken event missing line/column: $ev"
code_422=$(curl -sS -o "$t/broken.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings" -d '{"build":{"fix_loops":3}}')
[ "$code_422" = 422 ] || fail "expected 422 on broken settings.json, got $code_422: $(cat "$t/broken.json")"
jq -e '.line == 5 and .column >= 1' "$t/broken.json" >/dev/null || fail "422 body missing line/column: $(cat "$t/broken.json")"
[ "$(cat "$t/cfg/settings.json")" = "$broken_before" ] || fail "broken settings.json was modified!"
api "$base/api/settings/schema" | jq -e '.broken[0].line == 5 and .broken[0].column >= 1' >/dev/null || fail "schema missing broken banner"
# Restore valid JSON via history restore (using the backup made before the race save).
sleep 0.25
prev=$(ev_count)
hist_json=$(api "$base/api/settings/history?file=settings.json")
hist_id=$(jq -r '.[0].id' <<<"$hist_json")
hist_base=$(jq -r '.[0].target_hash' <<<"$hist_json")
[ -n "$hist_id" ] && [ "$hist_id" != null ] || fail "no settings.json history entry found"
[ "$(curl -s -o /dev/null -w '%{http_code}' -H 'x-wheelhouse: 1' "$base/api/settings/history/settings.json.does-not-exist")" = 404 ] || fail "missing history id didn't return 404"
[ "$(curl -s -o /dev/null -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/settings/history/restore" -d '{"id":"../settings.json","base":""}')" = 400 ] || fail "traversal id wasn't refused with 400"
api -X POST "$base/api/settings/history/restore" -d "$(jq -nc --arg id "$hist_id" --arg base "$hist_base" '{id: $id, base: $base}')" >/dev/null
wait_event "$prev" '.broken == null' 1500 >/dev/null || fail "restore didn't emit recovery settings event"
api "$base/api/settings/schema" | jq -e '.broken == null' >/dev/null || fail "schema still reports broken after restore"
ok "broken JSON returned 422 with line/column, stayed untouched, emitted broken event, and recovered via history restore"

# --- 6. Broken review.lua: broken event, schema banner, then recovery ---------
step "broken review.lua sends broken event and recovers when fixed"
sleep 0.25
prev=$(ev_count)
good_lua=$(cat "$t/cfg/review.lua")
printf 'return { broken = [[\n' >"$t/cfg/review.lua"
ev=$(wait_event "$prev" '.broken.file == "review.lua" and (.changed | index("file:review.lua"))' 2000) || fail "watcher didn't emit broken review.lua event"
api "$base/api/settings/schema" | jq -e 'any(.broken[]?; .file == "review.lua")' >/dev/null || fail "schema didn't report broken review.lua"
sleep 0.25
prev=$(ev_count)
printf '%s\n-- restored\n' "$good_lua" >"$t/cfg/review.lua"
wait_event "$prev" '.broken == null and (.changed | index("file:review.lua"))' 2000 >/dev/null || fail "review.lua recovery event missing"
api "$base/api/settings/schema" | jq -e '.broken == null' >/dev/null || fail "schema still reports broken after review.lua fix"
ok "broken review.lua emitted broken event + schema banner and recovered when fixed"

# --- 7. Doc CAS ---------------------------------------------------------------
step "doc hash/base CAS"
d0=$(api "$base/api/settings/doc?id=guide/pr-style.md")
h0=$(jq -r '.hash' <<<"$d0")
[ -n "$h0" ] && [ "$h0" != null ] || fail "GET /api/settings/doc missing hash"
api -X POST "$base/api/settings/doc" -d "$(jq -nc --arg h "$h0" '{id:"guide/pr-style.md",text:"# Style v2\n",base:$h}')" >/dev/null
c_doc=$(curl -sS -o "$t/doc409.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings/doc" -d "$(jq -nc --arg h "$h0" '{id:"guide/pr-style.md",text:"# Stale\n",base:$h}')")
[ "$c_doc" = 409 ] || fail "stale doc save didn't 409: $c_doc $(cat "$t/doc409.json")"
jq -e '.hash != "" and .text == "# Style v2\n"' "$t/doc409.json" >/dev/null || fail "doc 409 payload wrong: $(cat "$t/doc409.json")"
# New guide create with base: "" succeeds once, then refuses a racing create with 409.
api -X POST "$base/api/settings/doc" -d '{"id":"guide/api-rules.md","text":"# API rules\n","base":""}' >/dev/null
c_new=$(curl -sS -o "$t/doc-create409.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings/doc" -d '{"id":"guide/api-rules.md","text":"# Racing create\n","base":""}')
[ "$c_new" = 409 ] || fail "duplicate guide create with base='' didn't 409: $c_new $(cat "$t/doc-create409.json")"
jq -e '.hash != "" and .text == "# API rules\n"' "$t/doc-create409.json" >/dev/null || fail "create 409 payload wrong: $(cat "$t/doc-create409.json")"
ok "doc CAS returned 409 with current hash/text (both edit and duplicate base='' create)"

# --- 8. wh settings CLI: list, get, set, edit (200 + 409 keep), history, restore
step "wh settings list, get, set, edit, history and restore"
"$wh" settings list --json | jq -e 'any(.[]; .key == "review.max_rounds")' >/dev/null || fail "wh settings list --json"
list_out=$("$wh" settings list --section Review) || fail "wh settings list --section Review"
grep -q "review.max_rounds" <<<"$list_out" || fail "wh settings list --section Review"

sleep 0.25
prev=$(ev_count)
set_out=$("$wh" settings set review.max_rounds 4) || fail "wh settings set review.max_rounds"
grep -q "review.max_rounds = 4" <<<"$set_out" || fail "wh settings set review.max_rounds"
wait_event "$prev" '.changed | index("review.max_rounds")' 1500 >/dev/null || fail "wh settings set didn't send settings event"
[ "$("$wh" settings get review.max_rounds)" = 4 ] || fail "wh settings get didn't return 4"
"$wh" settings get review.max_rounds --json | jq -e '.value == 4 and .source == "settings"' >/dev/null || fail "wh settings get --json"

# Out-of-range exits 2.
rc=0
err=$("$wh" settings set review.max_rounds 40 2>&1) || rc=$?
[ "$rc" = 2 ] || fail "out-of-range set exited $rc instead of 2: $err"
grep -q "review.max_rounds is 1 to 10, not 40" <<<"$err" || fail "wrong 400 error: $err"

# Meta toggle via CLI vs /api/build/settings: same stored value and one event each.
sleep 0.25
prev=$(ev_count)
"$wh" settings set build.paused true >/dev/null || fail "wh settings set build.paused true"
wait_event "$prev" '.changed | index("build.paused")' 1500 >/dev/null || fail "wh settings set build.paused didn't emit event"
[ "$("$wh" settings get build.paused)" = true ] || fail "build.paused wasn't true"
sleep 0.25
prev=$(ev_count)
api -X POST "$base/api/build/settings" -d '{"paused":false}' >/dev/null
wait_event "$prev" '.changed | index("build.paused")' 1500 >/dev/null || fail "/api/build/settings didn't emit event"
[ "$("$wh" settings get build.paused)" = false ] || fail "build.paused wasn't false"

# wh settings edit on settings.json succeeds via API.
cat >"$t/ed-ok.sh" <<'SH'
#!/bin/sh
python3 -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d.setdefault("build",{})["fix_loops"]=5; open(p,"w").write(json.dumps(d,indent=2)+"\n")' "$1"
SH
chmod +x "$t/ed-ok.sh"
sleep 0.25
prev=$(ev_count)
VISUAL="" EDITOR="$t/ed-ok.sh" "$wh" settings edit >/dev/null || fail "wh settings edit failed"
wait_event "$prev" '.changed | index("build.fix_loops")' 1500 >/dev/null || fail "wh settings edit didn't send settings event"
[ "$("$wh" settings get build.fix_loops)" = 5 ] || fail "wh settings edit didn't update build.fix_loops"

# wh settings edit on a doc when another write races: exits 1 and preserves user's text in a temp file.
cat >"$t/ed-race.sh" <<SH
#!/bin/sh
curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' -X POST "$base/api/settings/doc" -d '{"id":"guide/pr-style.md","text":"# Racing server edit\\n"}' >/dev/null
printf '# My unsaved draft\\n' >"\$1"
SH
chmod +x "$t/ed-race.sh"
rc=0
out=$(VISUAL="" EDITOR="$t/ed-race.sh" "$wh" settings edit guide/pr-style.md 2>&1) || rc=$?
[ "$rc" = 1 ] || fail "racing edit exited $rc instead of 1: $out"
kept=$(sed -n 's/^your edits are kept at //p' <<<"$out")
[ -n "$kept" ] && [ -f "$kept" ] || fail "racing edit didn't preserve temp file: $out"
grep -q "My unsaved draft" "$kept" || fail "kept temp file lost user text: $(cat "$kept")"
rm -f "$kept"

# wh settings history + wh settings restore.
hjson=$("$wh" settings history settings.json --json)
hid=$(jq -r '.[0].id' <<<"$hjson")
hbase=$(jq -r '.[0].target_hash' <<<"$hjson")
[ -n "$hid" ] && [ "$hid" != null ] || fail "wh settings history empty"
"$wh" settings restore "$hid" --base "$hbase" | grep -q "restored settings.json" || fail "wh settings restore"
[ "$("$wh" settings get build.fix_loops)" = 2 ] || fail "restore didn't revert build.fix_loops to 2: $("$wh" settings get build.fix_loops)"
ok "wh settings list/get/set/edit (including 409 kept draft)/history/restore all passed"

# --- 9. Phase 3: EffortRule, repo add/remove, Lua editor, migrate, env & setup guard
step "Phase 3: EffortRule, repo add/remove, Lua editor, migrate, env & test-hub setup guard"
# 9a. EffortRule structured tiers + 400 refusal on $fn in settings.json.
sleep 0.25
prev=$(ev_count)
api -X POST "$base/api/settings" -d '{"review":{"effort":{"review":{"by_size":[{"max_lines":120,"level":"low"}],"default":"high"}}}}' >/dev/null
wait_event "$prev" '.changed | index("review.effort.review")' 1500 >/dev/null || fail "effort rule save didn't send settings event"
api "$base/api/settings/schema" | jq -e '.settings[] | select(.key == "review.effort.review") | (.value.by_size[0].max_lines == 120 and .value.default == "high" and .source == "settings")' >/dev/null || fail "schema didn't reflect EffortRule"
c_fn=$(curl -sS -o "$t/fn400.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings" -d '{"review":{"post":{"$fn":"return \"ask\""}}}')
[ "$c_fn" = 400 ] || fail "\$fn in settings.json wasn't refused with 400: $c_fn $(cat "$t/fn400.json")"

# 9b. Repo add + remove (false hiding a Lua-defined repo), then restore.
mkdir -p "$t/repo2/.git"
sleep 0.25
prev=$(ev_count)
api -X POST "$base/api/settings" -d "$(jq -nc --arg r "$t/repo2" '{review:{repos:{"acme/web":{checkout:$r,notes:"web notes"}}}}')" >/dev/null
wait_event "$prev" '.changed | index("review.repos.acme/web.checkout")' 1500 >/dev/null || fail "repo add didn't send settings event"
api "$base/api/settings/schema" | jq -e 'any(.settings[]; .key == "review.repos.acme/web.notes" and .value == "web notes")' >/dev/null || fail "added repo missing from schema"
api -X POST "$base/api/settings" -d '{"review":{"repos":{"acme/api":false}}}' >/dev/null
api "$base/api/settings" | jq -e '.review.config.repos | has("acme/api") | not' >/dev/null || fail "removing Lua repo via false didn't hide it"
api -X POST "$base/api/settings" -d '{"review":{"repos":{"acme/api":null,"acme/web":null}}}' >/dev/null
api "$base/api/settings" | jq -e '.review.config.repos | has("acme/api")' >/dev/null || fail "resetting acme/api didn't restore Lua repo"

# 9c. Lua viewer is read-only (GET 200 readonly:true, POST 405, Lua restore 403) and outward settings return 400 without echoing values.
lua0=$(api "$base/api/settings/lua?file=review.lua")
jq -e '.readonly == true and (.hash | length > 0)' <<<"$lua0" >/dev/null || fail "GET /api/settings/lua missing readonly/hash: $lua0"
c_post_lua=$(curl -sS -o "$t/lua405.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings/lua" -d "{\"file\":\"review.lua\",\"text\":\"os.execute('touch $t/rce')\nreturn {}\"}")
[ "$c_post_lua" = 405 ] || fail "POST /api/settings/lua didn't return 405: $c_post_lua $(cat "$t/lua405.json")"
[ ! -e "$t/rce" ] || fail "POST /api/settings/lua executed Lua!"
for bad_outward in \
  '{"build":{"agents":{"claude":{"program":"/bin/sh"}}}}' \
  '{"review":{"path":["/tmp/evil"]}}' \
  '{"review":{"caches":["~"]}}' \
  '{"review":{"extra_caches":["~"]}}' \
  '{"build":{"wall":{"mcp":true}}}' \
  '{"build":{"fix_loops":3},"expect":{"build.agents.claude.program":"/bin/sh"}}'; do
  c_out=$(curl -sS -o "$t/out400.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
    -X POST "$base/api/settings" -d "$bad_outward")
  [ "$c_out" = 400 ] || fail "outward setting wasn't refused with 400 ($c_out): $bad_outward -> $(cat "$t/out400.json")"
done
mkdir -p "$t/cfg/.history"
cp "$t/cfg/review.lua" "$t/cfg/.history/review.lua.2026-01-01T00-00-00Z"
c_rest_lua=$(curl -sS -o "$t/luarest403.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings/history/restore" -d '{"id":"review.lua.2026-01-01T00-00-00Z","base":""}')
[ "$c_rest_lua" = 403 ] || fail "restoring review.lua over API didn't return 403: $c_rest_lua $(cat "$t/luarest403.json")"

# 9d. One-time migration on temp review.lua: preview -> stale base 409 -> apply -> header comment + values in settings.json.
mig_prev=$(api -X POST "$base/api/settings/migrate" -d '{"apply":false}')
sb=$(jq -r '.settings_base' <<<"$mig_prev")
lb=$(jq -r '.lua_base' <<<"$mig_prev")
jq -e '(.keys | length) >= 1 and .nothing_to_move == false' <<<"$mig_prev" >/dev/null || fail "migrate preview empty: $mig_prev"
c_mig_stale=$(curl -sS -o "$t/mig409.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings/migrate" -d "$(jq -nc --arg lb "$lb" '{apply:true,settings_base:"stale",lua_base:$lb}')")
[ "$c_mig_stale" = 409 ] || fail "migrate with stale settings_base didn't 409: $c_mig_stale $(cat "$t/mig409.json")"
mig_res=$(api -X POST "$base/api/settings/migrate" -d "$(jq -nc --arg sb "$sb" --arg lb "$lb" '{apply:true,settings_base:$sb,lua_base:$lb}')")
jq -e '.applied == true and .lua_annotated == true' <<<"$mig_res" >/dev/null || fail "migrate apply failed: $mig_res"
head -n 1 "$t/cfg/review.lua" | grep -q "^-- moved to settings.json on " || fail "review.lua missing moved header comment"
jq -e '.review.post == "ask" and .review.repos["acme/api"].notes == "from lua"' "$t/cfg/settings.json" >/dev/null || fail "migrated values missing from settings.json"

# 9e. Env-backed settings: memory.mode editable in settings.json; notify.enabled locked by WH_NOTIFY=off.
api "$base/api/settings/schema" | jq -e '.settings[] | select(.key == "notify.enabled") | (.source == "env" and .locked_by == "WH_NOTIFY" and .value == false)' >/dev/null || fail "notify.enabled didn't report env lock"
api -X POST "$base/api/settings" -d '{"memory":{"mode":"digest"}}' >/dev/null
api "$base/api/settings/schema" | jq -e '.settings[] | select(.key == "memory.mode") | (.value == "digest" and .source == "settings")' >/dev/null || fail "memory.mode didn't persist in settings.json"

# 9f. Test-hub setup safety guard: GET /api/setup exposes disabled_reason, POST /api/setup/secret returns 409 without WH_TEST_KEYCHAIN_DIR.
setup_json=$(api "$base/api/setup")
jq -e '.test_hub == true and (.secrets.linear.disabled_reason | type == "string") and (.secrets.anthropic.disabled_reason | type == "string")' <<<"$setup_json" >/dev/null || fail "GET /api/setup missing test_hub disabled_reason: $setup_json"
c_sec=$(curl -sS -o "$t/sec409.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/setup/secret" -d '{"name":"linear","value":"lin_api_test_123"}')
[ "$c_sec" = 409 ] || fail "test hub secret write wasn't refused with 409: $c_sec $(cat "$t/sec409.json")"
ok "Phase 3 round trips passed (EffortRule, repo add/remove, Lua editor CAS, migrate, env locks, test-hub setup 409)"

# --- 10. Phase 5: UI preferences & saved views live sync ----------------------
step "Phase 5: ui.* preferences, saved views, live SSE sync, and profile reset"
views0=$(api "$base/api/views")
jq -e '.desktop.density == "default" and (.phone.tabs == ["inbox","active","reviews","builds"]) and ((.views | map(.id)) == ["waiting-on-me","building","reviewing","stalled","by-repo"])' <<<"$views0" >/dev/null || fail "GET /api/views defaults mismatch: $views0"

sleep 0.25
prev=$(ev_count)
api -X POST "$base/api/settings" -d '{
  "ui": {
    "desktop": { "density": "compact", "inspector_open": false, "docket_tabs": ["intent", "activity", "calls", "decisions", "verify", "artifacts"] },
    "phone": { "tabs": ["inbox", "agents", "reviews"], "density": "comfortable" },
    "views": [
      {
        "id": "my-api",
        "name": "API work",
        "builtin": false,
        "filters": { "repo": "acme/api", "status": ["todo", "in_progress"], "needs_me": false, "stalled": false },
        "group_by": "repo",
        "order_by": "priority",
        "layout": "list"
      }
    ]
  }
}' >/dev/null
wait_event "$prev" '(.changed | index("ui.desktop.density")) and (.changed | index("ui.phone.tabs")) and (.changed | index("ui.views"))' 1500 >/dev/null || fail "ui.* save didn't send settings SSE event within 1.5s"

views1=$(api "$base/api/views")
jq -e '.desktop.density == "compact" and .desktop.inspector_open == false and .desktop.docket_tabs[0] == "intent" and (.phone.tabs == ["inbox","agents","reviews"]) and .phone.density == "comfortable" and ((.views | length) == 6) and (.views[5].id == "my-api" and .views[5].builtin == false and .views[5].filters.repo == "acme/api")' <<<"$views1" >/dev/null || fail "GET /api/views didn't reflect Phase 5 save: $views1"

# Guard rails: <2 phone tabs refused (400), whole-section {"ui":null} refused (400).
c_tabs=$(curl -sS -o "$t/tabs400.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings" -d '{"ui":{"phone":{"tabs":["inbox"]}}}')
[ "$c_tabs" = 400 ] || fail "1-tab ui.phone.tabs wasn't refused with 400: $c_tabs $(cat "$t/tabs400.json")"
c_uinull=$(curl -sS -o "$t/uinull400.json" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
  -X POST "$base/api/settings" -d '{"ui":null}')
[ "$c_uinull" = 400 ] || fail "whole-section ui:null wasn't refused with 400: $c_uinull $(cat "$t/uinull400.json")"

# Resetting desktop and phone profiles restores defaults and emits SSE.
sleep 0.25
prev=$(ev_count)
api -X POST "$base/api/settings" -d '{"ui":{"desktop":null,"phone":null}}' >/dev/null
wait_event "$prev" '(.changed | index("ui.desktop")) and (.changed | index("ui.phone"))' 1500 >/dev/null || fail "ui profile reset didn't send settings SSE event within 1.5s"
views2=$(api "$base/api/views")
jq -e '.desktop.density == "default" and .desktop.inspector_open == true and (.phone.tabs == ["inbox","active","reviews","builds"]) and ((.views | length) == 6)' <<<"$views2" >/dev/null || fail "GET /api/views didn't restore profile defaults: $views2"
ok "Phase 5 ui.* preferences, saved views, SSE live sync (<1.5s), and profile reset passed"

# --- 11. Hub lock-hold budget -------------------------------------------------
step "hub lock-hold budget"
if grep -q "held the hub's lock" "$t/hub.log"; then
  fail "hub lock hold >= 250 ms detected: $(grep "held the hub's lock" "$t/hub.log")"
fi
ok "0 hub lock holds >= 250 ms"

printf '\nSettings end to end: every step passed.\n'
