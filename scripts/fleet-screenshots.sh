#!/usr/bin/env bash
# Render the fleet's screenshots (getwheelhouse.dev's "Two Macs" pages) from a
# made-up pair of Macs, so nothing of yours shows up in them: two hubs on this
# Mac, side by side, as a MacBook Pro's (node mbp, dockets D-) and a Mac
# Studio's (node studio, dockets S-) would be, each with its own HOME, state,
# keys, port, stand-in Rex, and a stand-in for scutil that names it.
#
# - The two pair as docs/fleet.md says: wh fleet init on the MacBook Pro, its
#   root key backed up, wh fleet join on the Studio, wh fleet add with the code
#   and the six words. Each serves acme/* and every repo's memory, answers the
#   other's prompts, and the phone goes through the Studio.
# - On the MacBook Pro, "Retry failed webhook deliveries" is worked in
#   ~/code/acme-api on feat/webhook-retries, with a commit not pushed and a
#   change not committed; its pen goes to the Studio with that work, and an
#   agent goes on with it there, in the worktree the Studio made.
# - On the Studio, an agent asks to run the catalog import's tests, and
#   another asks you a question: both in the MacBook Pro's Inbox.
# - Then the Studio's hub stops, and the MacBook Pro shows it asleep.
#
# Nothing touches your Rex, Herdr, hub, Tailscale, GitHub, Linear, Keychain
# or ~/.config, and no push is sent (WH_PUSH_SINK). Needs jq, git, Node 22 or
# later, uv (for Playwright WebKit) and, for Wheelhouse.app's shots, Xcode 26.
#
#   scripts/fleet-screenshots.sh           # render the screenshots
#   scripts/fleet-screenshots.sh --serve   # keep both hubs running: the
#                                          # MacBook Pro's app at
#                                          # http://127.0.0.1:7461, the
#                                          # Studio's at :7462 (Ctrl-C stops them)
#   scripts/fleet-screenshots.sh --names   # every shot this takes, by name
#   scripts/fleet-screenshots.sh --fleet   # print `wh fleet` on each, and stop
#
# SHOTS takes only the web shots whose names (docs/images, without .png)
# match its comma-separated globs; MAC_SHOTS only Wheelhouse.app's (pen). With
# only one of them set, only that kind is shot.
# jq programs are single-quoted on purpose: $b and the like are jq's.
# shellcheck disable=SC2016
set -euo pipefail
mode=""
case "${1:-}" in
  --serve) mode=serve ;;
  --fleet) mode=fleet ;;
  --names)
    for look in light dark; do
      printf '%s\n' "fleet-pen-away-$look" "fleet-pen-here-$look" "fleet-hand-$look" "fleet-inbox-$look" "fleet-asleep-$look" \
        "phone-fleet-pen-$look" "phone-fleet-inbox-$look"
    done
    printf '%s\n' mac-fleet-pen-light mac-fleet-pen-dark
    exit 0
    ;;
  "") ;;
  *) echo "usage: $0 [--serve | --names | --fleet]" >&2; exit 2 ;;
esac
only="${SHOTS:-}"
mac_only="${MAC_SHOTS:-}"
if [ -n "$only" ] && [ -z "$mac_only" ]; then mac_only=none; fi
if [ -n "$mac_only" ] && [ -z "$only" ]; then only=none; fi
[ "$only" = all ] && only=""
[ "$mac_only" = all ] && mac_only=""

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
images="$root/docs/images"
# Its links resolved: git and the hub name folders by where they really are.
t=$(cd "$(mktemp -d)" && pwd -P)
port=${PORT:-7460}
pids=()
cleanup() {
  for p in "${pids[@]:-}"; do
    [ -n "$p" ] && kill "$p" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  rm -rf "$t"
}
trap cleanup EXIT
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  for h in mbp studio; do
    printf '\n%s log:\n' "$h" >&2
    tail -15 "$t/$h/hub.log" >&2 || true
  done
  exit 1
}
until_() { # what command...
  local what=$1
  shift
  for _ in $(seq 90); do
    "$@" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$what"
}

"$here/web-build.sh" >/dev/null
cargo build --release --quiet --manifest-path "$root/Cargo.toml"
wh="$root/target/release/wh"
mkdir -p "$images"

unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS WH_RUNTIME
export WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_HC=/usr/bin/false WH_HERDR_APP=/usr/bin/false WH_RUNTIME=rex

# --- Two Macs ----------------------------------------------------------------
macs=(mbp studio)
name_of() { case $1 in mbp) echo "MacBook Pro" ;; studio) echo "Mac Studio" ;; esac; }
host_of() { case $1 in mbp) echo "macbook-pro" ;; studio) echo "mac-studio" ;; esac; }
prefix_of() { case $1 in mbp) echo D ;; studio) echo S ;; esac; }
port_of() { case $1 in mbp) echo $((port + 1)) ;; studio) echo $((port + 2)) ;; esac; }
base() { printf 'http://127.0.0.1:%s' "$(port_of "$1")"; }
api() { curl -fsS --max-time 20 -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
sock() { cat "$t/$1/sock"; }
ago() { date -u -v-"$1"M +%Y-%m-%dT%H:%M:%SZ; }
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }

for h in "${macs[@]}"; do
  d=$t/$h
  mkdir -p "$d/home/code" "$d/bin"
  printf '%s' "$(mktemp -u /tmp/wh-fs.XXXX).sock" >"$d/sock"
  printf '{"fleet": {"node": "%s", "prefix": "%s"}}\n' "$h" "$(prefix_of "$h")" >"$d/settings.json"
  # The hub asks scutil what this Mac is called: the made-up Mac's names, never yours.
  cat >"$d/bin/scutil" <<EOF
#!/bin/sh
case "\$2" in
  ComputerName) echo "$(name_of "$h")" ;;
  LocalHostName) echo "$(host_of "$h")" ;;
  *) exit 1 ;;
esac
EOF
  chmod +x "$d/bin/scutil"
  jq -n --arg home "$d/home" '{home: $home, pasted: [], keys: [], focused: [],
    listeners: [{endpoint: "unix:///tmp/rex.sock", transport: "unix"}],
    sessions: [{session_id: "session:work", label: "acme", windows: [{window_id: "window:1", label: "work", blocks: []}]}]}' >"$d/rex.json"
done
# As each Mac, from a shell on it (or, with REX_BLOCK, as an agent in a pane there).
as() { # mac command...
  local d=$t/$1
  shift
  ${exec_as:+exec} env HOME="$d/home" USER=you PATH="$d/bin:$PATH" WH_STATE="$d/state" WH_SOCKET="$(cat "$d/sock")" WH_HTTP="127.0.0.1:$(port_of "${d##*/}")" \
    WH_SETTINGS="$d/settings.json" WH_REX="$here/fake-rex" WH_WORLD="$d/rex.json" \
    WH_REVIEW_CONFIG="$d/none.lua" WH_BUILD_CONFIG="$d/none.lua" WH_BUILD_DATA="$d/build" WH_REVIEW_DATA="$d/review" \
    WH_PUSH_SINK="$d/pushes.jsonl" "$@"
}
start() { # mac
  # exec: the pid kept is the hub's own, not a subshell's around it.
  (exec_as=1 as "$1" "$wh" serve) >>"$t/$1/hub.log" 2>&1 &
  local pid=$!
  pids+=("$pid")
  printf '%s' "$pid" >"$t/$1/pid"
  until_ "$1's hub didn't start" api "$(base "$1")/api/state"
}
stop() { # mac
  local pid
  pid=$(cat "$t/$1/pid")
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 40); do api "$(base "$1")/api/state" >/dev/null 2>&1 || return 0; sleep 0.25; done
  fail "$1's hub didn't stop"
}
world() { # mac [jq options] filter
  local d=$t/$1
  shift
  jq "$@" "$d/rex.json" >"$d/rex.tmp" && mv "$d/rex.tmp" "$d/rex.json"
}
# A session id shaped as Claude Code's (a UUID), the same for a block each time.
sid() { printf %s "$1" | shasum | sed -E 's/^(.{8})(.{4})(.{4})(.{4})(.{12}).*/\1-\2-\3-\4-\5/'; }
# An agent starting in a folder. Its pane is in the stand-in Rex first, as a
# shell, until the hub knows its name; then Claude Code starts in it, so its
# docket records the pane's name, and its SessionStart hook says where.
agent() { # mac block label cwd
  world "$1" --arg b "$2" --arg l "$3" --arg c "$4" '.sessions[0].windows[0].blocks += [{block_id: $b, label: $l, cwd: $c, process: "zsh", records: []}]'
  until_ "$1's hub doesn't see the pane $2" api -X POST "$(base "$1")/api/panes/name" -d "$(jq -nc --arg b "$2" --arg n "$3" '{block: $b, name: $n}')"
  world "$1" --arg b "$2" --arg at "$(now)" '(.sessions[0].windows[0].blocks[] | select(.block_id == $b)) |= . + {process: "claude", records: [{state: "idle", app: "claude-code", updated_at: $at}]}'
  until_ "$1's hub doesn't see the agent in $2" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base "$1")/api/state | jq -e --arg b '$2' 'any(.agents[]; .block == \$b)' >/dev/null"
  jq -nc --arg s "$(sid "$2")" --arg c "$4" '{session_id: $s, source: "startup", cwd: $c}' |
    as "$1" env REX_BLOCK="$2" WH_HOOK_ANY_AGENT=1 "$wh" hook --agent claude-code SessionStart >/dev/null || fail "$1's agent's SessionStart hook"
}
gone() { world "$1" --arg b "$2" '.sessions[0].windows[0].blocks |= map(select(.block_id != $b))'; }
state_of() { # mac block state [jq record fields]
  local more=${4:-}
  [ -n "$more" ] || more='{}'
  world "$1" --arg b "$2" --arg s "$3" --arg at "$(now)" --argjson more "$more" \
    '(.sessions[].windows[].blocks[] | select(.block_id == $b) | .records) = [{state: $s, app: "claude-code", updated_at: $at} + $more]'
}
docket_of() { api "$(base "$1")/api/state" | jq -r --arg b "$2" '.agents[] | select(.block == $b) | .docket // empty'; }
hook() { # mac block event payload
  api -X POST "$(base "$1")/api/hook" -d "$(jq -nc --arg b "$2" --arg e "$3" --argjson p "$4" '{event: $e, agent: "claude-code", block: $b, payload: $p}')" >/dev/null
}
prompt() { hook "$1" "$2" UserPromptSubmit "$(jq -nc --arg t "$3" --arg s "$(sid "$2")" '{session_id: $s, prompt: $t}')"; }
reply() { hook "$1" "$2" Stop "$(jq -nc --arg t "$3" '{last_assistant_message: $t}')"; sleep 1; }
gitq() { git -c user.name="You" -c user.email=you@example.invalid -c commit.gpgsign=false -c init.defaultBranch=main "$@"; }

# acme/api, cloned on each Mac at ~/code/acme-api.
origin=$t/origin/api.git
gitq init -q --bare "$origin"
seed=$t/seed
gitq clone -q "$origin" "$seed" 2>/dev/null
mkdir -p "$seed/src/webhooks"
printf 'export async function deliver(event) {\n  return post(event.url, event.body);\n}\n' >"$seed/src/webhooks/deliver.ts"
printf '# acme/api\n' >"$seed/README.md"
gitq -C "$seed" add -A
gitq -C "$seed" commit -q -m "Deliver webhooks"
gitq -C "$seed" push -q origin HEAD:main
for h in "${macs[@]}"; do
  gitq clone -q "$origin" "$t/$h/home/code/acme-api" 2>/dev/null
  gitq -C "$t/$h/home/code/acme-api" remote set-url origin https://example.invalid/acme/api.git
done

# Claude Code's hooks, in each made-up HOME, so the apps show them on.
for h in "${macs[@]}"; do HOME="$t/$h/home" "$wh" hooks install >/dev/null; done
for h in "${macs[@]}"; do start "$h"; done

# --- The MacBook Pro's work ----------------------------------------------------
api_m="$t/mbp/home/code/acme-api"
mk() { api -X POST "$(base "$1")/api/dockets" -d "$(jq -nc --arg t "$2" '{title: $t}')" | jq -r .docket; }
# Earlier this week's, so the work in flight is D-12.
n=0
for title in "Upgrade the Postgres driver" "Flaky checkout test on CI" "Session cookies: SameSite=Lax" "Move CI to the larger runners" \
  "Paginate the orders export" "Bump the Node image to 24" "Audit log for API key changes" "Fix the timezone in invoice emails" \
  "Cache product images at the edge" "Remove the v1 search endpoint" "Rate limits on the public API"; do
  n=$((n + 1))
  d=$(mk mbp "$title")
  case $n in 11) as mbp "$wh" set "$d" --status in_progress >/dev/null ;; 6) as mbp "$wh" set "$d" --status dropped >/dev/null ;; *) as mbp "$wh" set "$d" --status "done" >/dev/null ;; esac
done
gitq -C "$api_m" checkout -q -b feat/webhook-retries
agent mbp block:mbp-1 webhooks "$api_m"
until_ "the MacBook Pro's agent has no docket" sh -c "[ -n \"\$(curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/state | jq -r '.agents[] | select(.block == \"block:mbp-1\") | .docket // empty')\" ]"
P=$(docket_of mbp block:mbp-1)
as mbp "$wh" set "$P" --title "Retry failed webhook deliveries" >/dev/null
as mbp "$wh" intent "$P" - >/dev/null <<'EOF'
A flaky endpoint shouldn't lose events: a 5xx or a timeout is retried with backoff, and a 4xx stops at once.

## Acceptance

- [x] Up to 3 retries, with backoff and jitter
- [ ] Each retry logged with its attempt number
- [ ] A delivery that gives up goes to the dead-letter queue
EOF
prompt mbp block:mbp-1 "Retry webhook deliveries that fail with a 5xx or time out: 3 times, 1s, 2s and 4s, with jitter. A 4xx fails at once."
printf 'export async function deliver(event, tries = 3) {\n  for (let i = 0; ; i++) {\n    const r = await post(event.url, event.body);\n    if (r.ok || r.status < 500 || i + 1 >= tries) return r;\n    await sleep(backoff(i));\n  }\n}\n' >"$api_m/src/webhooks/deliver.ts"
gitq -C "$api_m" commit -q -am "Retry 5xx and timeouts with backoff"
printf '\nexport const backoff = (i) => 1000 * 2 ** i * (0.5 + Math.random());\n' >>"$api_m/src/webhooks/deliver.ts"
reply mbp block:mbp-1 "Retries are in **\`deliver.ts\`**: 5xx and timeouts retry 3 times with backoff and jitter; a 4xx fails at once. Committed on \`feat/webhook-retries\` (not pushed); the jitter's still uncommitted. Next: log each attempt."
as mbp "$wh" note "$P" "Backoff is 1s, 2s, 4s, each times a jitter of 0.5 to 1.5." >/dev/null
# Another agent at work here, on the dashboard.
web_m="$t/mbp/home/code/acme-web"
gitq init -q "$web_m"
printf '# acme/web\n' >"$web_m/README.md"
gitq -C "$web_m" add -A
gitq -C "$web_m" commit -q -m "Start"
gitq -C "$web_m" remote add origin https://example.invalid/acme/web.git
agent mbp block:mbp-2 dashboard "$web_m"
until_ "the dashboard agent has no docket" sh -c "[ -n \"\$(curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/state | jq -r '.agents[] | select(.block == \"block:mbp-2\") | .docket // empty')\" ]"
W=$(docket_of mbp block:mbp-2)
as mbp "$wh" set "$W" --title "Dark mode for the settings page" >/dev/null
prompt mbp block:mbp-2 "Add dark mode to the settings page, following the system setting."
state_of mbp block:mbp-2 working

# --- The Studio's work ---------------------------------------------------------
api_s="$t/studio/home/code/acme-api"
n=0
for title in "Nightly backups to the archive bucket" "Profile the search index build" "Load test the checkout API" \
  "Benchmark the image resizer" "Reindex products after the catalog import" "Train the spam classifier on November's reports"; do
  n=$((n + 1))
  d=$(mk studio "$title")
  case $n in 6) as studio "$wh" set "$d" --status in_progress >/dev/null ;; *) as studio "$wh" set "$d" --status "done" >/dev/null ;; esac
done
agent studio block:studio-1 catalog "$api_s"
agent studio block:studio-2 search "$api_s"
until_ "the Studio's agents have no dockets" sh -c "[ \$(curl -fsS -H 'x-wheelhouse: 1' $(base studio)/api/state | jq '[.agents[] | select(.docket != null)] | length') -ge 2 ]"
C=$(docket_of studio block:studio-1)
Q=$(docket_of studio block:studio-2)
as studio "$wh" set "$C" --title "Catalog import retries on a 5xx" >/dev/null
as studio "$wh" set "$Q" --title "Search ranking for partial SKUs" >/dev/null
prompt studio block:studio-1 "The nightly catalog import gives up on the first 5xx from the supplier. Retry it like the webhooks do, then run its tests."
prompt studio block:studio-2 "Partial SKU searches (\"AC-12\") rank exact matches below fuzzy ones. Fix the ranking."
reply studio block:studio-2 "Exact SKU prefixes now rank first; fuzzy matches follow by score."

# --- The fleet ---------------------------------------------------------------------
pass="a stand-in passphrase for the screenshots"
as mbp "$wh" fleet init >/dev/null || fail "wh fleet init"
printf '%s\n%s\n' "$pass" "$pass" | as mbp "$wh" fleet backup-root "$t/root.sealed" >/dev/null || fail "wh fleet backup-root"
printf '%s\n' "$pass" | as studio "$wh" fleet restore-root "$t/root.sealed" --check >/dev/null || fail "the drill"
as studio "$wh" fleet join --url "$(base studio)" >"$t/join" || fail "wh fleet join"
code=$(grep -o 'whpair1\.[^ ]*' "$t/join" | head -1)
words=$(sed -n '/Read them from this screen/{n;n;p;}' "$t/join" | xargs)
as mbp "$wh" fleet add studio --prefix S --code "$code" --fingerprint "$words" --url "$(base mbp)" >/dev/null || fail "wh fleet add"
for h in "${macs[@]}"; do
  as "$h" "$wh" settings set fleet.serve '["acme/*","memory:*"]' >/dev/null || fail "fleet.serve on $h"
  as "$h" "$wh" settings set fleet.phone_origin studio >/dev/null || fail "fleet.phone_origin on $h"
done
as mbp "$wh" settings set fleet.answer '["studio"]' >/dev/null || fail "fleet.answer on mbp"
as studio "$wh" settings set fleet.answer '["mbp"]' >/dev/null || fail "fleet.answer on the studio"
# Each reads its folders' repos at start: what it serves, and the clone a pen's work goes into.
for h in "${macs[@]}"; do stop "$h"; start "$h"; done
until_ "the Studio doesn't hold $P" api "$(base studio)/api/dockets/$P"
until_ "the MacBook Pro doesn't hold $C" api "$(base mbp)/api/dockets/$C"

# A memory from each Mac, recalled on both.
as mbp env REX_BLOCK=block:mbp-1 "$wh" remember --repo acme/api --type gotcha "Webhook tests need the fake clock: real timers make the backoff tests take 7 s." >/dev/null
as studio env REX_BLOCK=block:studio-1 "$wh" remember --repo acme/api --type convention "The supplier's API rate-limits at 10 requests a second: batch catalog calls." >/dev/null

# --- The pen -------------------------------------------------------------------------
# The webhooks agent stops on the MacBook Pro, leaving the docket open; it goes to
# the Studio, work and all.
as mbp env REX_BLOCK=block:mbp-1 "$wh" leave --reason "going on on the Mac Studio" >/dev/null || fail "the webhooks agent didn't leave $P"
until_ "the webhooks agent is still on $P" sh -c "! curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/dockets/$P | jq -e '.docket.agents | any(.on)'"
as mbp "$wh" pen give "$P" >"$t/give" 2>&1 || fail "wh pen give $P: $(cat "$t/give")"
# Its pane closes after.
gone mbp block:mbp-1
until_ "the Studio didn't take $P's work in" sh -c "as_ok=\$(sqlite3 $t/studio/state/wheelhouse.db \"SELECT 1 FROM fleet_work WHERE docket = '$P' AND way = 'took'\"); [ -n \"\$as_ok\" ]"
taken=$(sqlite3 "$t/studio/state/wheelhouse.db" "SELECT path FROM fleet_work WHERE docket = '$P' AND way = 'took' ORDER BY rowid DESC LIMIT 1")
# An agent goes on with it on the Studio, in the worktree it made.
agent studio block:studio-3 retries "$taken"
until_ "the Studio's webhooks agent has no docket" sh -c "[ -n \"\$(curl -fsS -H 'x-wheelhouse: 1' $(base studio)/api/state | jq -r '.agents[] | select(.block == \"block:studio-3\") | .docket // empty')\" ]"
as studio env REX_BLOCK=block:studio-3 "$wh" join "$P" >/dev/null || fail "the Studio's agent didn't join $P"
prompt studio block:studio-3 "Go on with the webhook retries: log each attempt with its number, then the dead-letter queue."
reply studio block:studio-3 "Each retry logs \`webhook.retry\` with \`attempt\` and the status it got. Next: the dead-letter queue."
state_of studio block:studio-3 working
cp "$t/give" "$t/give.txt"
as studio "$wh" pen work "$P" >"$t/work.txt" 2>&1 || true

# What waits on you on the Studio: a prompt, and a question.
state_of studio block:studio-1 blocked '{"kind": "permission", "msg": "Bash: pnpm test --filter catalog-import"}'
as studio env REX_BLOCK=block:studio-2 "$wh" send --to me --subject "Partial SKUs" --option "Prefix first" --option "Score only" \
  "Should a SKU prefix always outrank a fuzzy match, even a closer one? Prefix first is what support asked for; I'd go with it, and I'm writing its tests meanwhile." >/dev/null ||
  fail "the Studio's agent's question"
until_ "the MacBook Pro's Inbox has no Studio prompt" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/state | jq -e '[.. | objects | select(.msg? == \"Bash: pnpm test --filter catalog-import\")] | length > 0'"
until_ "the MacBook Pro's Inbox has no Studio question" sh -c "curl -fsS -H 'x-wheelhouse: 1' $(base mbp)/api/state | jq -e '.fleet_items.messages | length > 0'"
sleep 2

if [ "$mode" = fleet ]; then
  for h in "${macs[@]}"; do printf '\n$ wh fleet   # on %s\n' "$(name_of "$h")"; as "$h" "$wh" fleet; done
  printf '\n$ wh pen give %s   # on the MacBook Pro\n' "$P"; cat "$t/give.txt"
  printf '\n$ wh pen work %s   # on the Mac Studio\n' "$P"; cat "$t/work.txt"
  printf '\n$ wh pen %s   # on the MacBook Pro\n' "$P"; as mbp "$wh" pen "$P"
  printf '\n$ wh fleet repos --mine acme   # on the MacBook Pro\n'; as mbp "$wh" fleet repos --mine acme
  exit 0
fi
if [ "$mode" = serve ]; then
  echo "Two Macs: the MacBook Pro's app at $(base mbp), the Mac Studio's at $(base studio); $P is on the Studio's pen (Ctrl-C stops them)"
  wait "${pids[@]}"
  exit 0
fi

# --- The shots ---------------------------------------------------------------------
manifest="$t/shots.json"
echo '[]' >"$manifest"
shot() { # url out look size [script]
  local name g picked=""
  name=$(basename "$2" .png)
  if [ -z "$only" ]; then picked=1; else
    set -f
    for g in ${only//,/ }; do
      # shellcheck disable=SC2254
      case $name in $g) picked=1 ;; esac
    done
    set +f
  fi
  [ -n "$picked" ] || return 0
  jq --arg u "$1" --arg o "$2" --arg l "$3" --arg s "$4" --arg js "${5:-}" \
    '. + [{url: $u, out: $o, scheme: $l, size: $s, require_css: true} + (if $js == "" then {} else {script: $js} end)]' \
    "$manifest" >"$manifest.new" && mv "$manifest.new" "$manifest"
}
shoot() {
  if [ "$(jq length "$manifest")" -gt 0 ]; then
    HOME="${REAL_HOME:-$HOME}" uv run -q --with playwright --with pillow python -I "$here/shot.py" --batch "$manifest" | sed "s|$root/||"
  fi
  echo '[]' >"$manifest"
}
docket_js='(async () => { const seg = [...document.querySelectorAll(".docket-seg button")].find(b => b.textContent.trim() === "Docket"); if (seg && !seg.classList.contains("on")) { seg.click(); await new Promise(r => setTimeout(r, 450)); } })()'
# The pen's entries in Activity, on the Mac that holds it now.
activity_js='(async () => { const seg = [...document.querySelectorAll(".docket-seg button")].find(b => b.textContent.trim() === "Docket"); if (seg && !seg.classList.contains("on")) { seg.click(); await new Promise(r => setTimeout(r, 450)); } const h = [...document.querySelectorAll(".docket-main *")].filter(x => /handed the pen to/.test(x.textContent)).pop(); h?.scrollIntoView({block: "center"}); await new Promise(r => setTimeout(r, 400)); })()'
# Hand to, pressed on a docket an agent works here: the hub asks first.
hand_js='(async () => { const seg = [...document.querySelectorAll(".docket-seg button")].find(b => b.textContent.trim() === "Docket"); if (seg && !seg.classList.contains("on")) { seg.click(); await new Promise(r => setTimeout(r, 450)); } const b = [...document.querySelectorAll("button")].find(x => /^Hand to /.test(x.textContent.trim())); b?.click(); await new Promise(r => setTimeout(r, 900)); })()'
mbp_url=$(base mbp)
studio_url=$(base studio)
for look in light dark; do
  shot "$mbp_url/#/d/$P" "$images/fleet-pen-away-$look.png" "$look" desktop "$docket_js"
  shot "$studio_url/#/d/$P" "$images/fleet-pen-here-$look.png" "$look" desktop "$activity_js"
  shot "$mbp_url/#/d/$W" "$images/fleet-hand-$look.png" "$look" desktop "$hand_js"
  shot "$mbp_url/#/inbox" "$images/fleet-inbox-$look.png" "$look" desktop
  shot "$mbp_url/#/d/$P" "$images/phone-fleet-pen-$look.png" "$look" phone "$docket_js"
  shot "$mbp_url/#/inbox" "$images/phone-fleet-inbox-$look.png" "$look" phone
done
shoot

# Wheelhouse.app on the MacBook Pro: the docket on the Studio's pen.
if [ "$mac_only" = none ]; then
  :
elif grep -qE "Swift version (6\.[2-9]|[7-9])" <<<"$(swift --version 2>/dev/null)"; then
  (cd "$root/mac" && swift build -c release --product Wheelhouse >/dev/null)
  mkdir -p "$t/mac"
  WH_APP_HUB="$mbp_url" WH_SNAP_HERDR="$P" "$root/mac/.build/release/Wheelhouse" --snapshot "$t/mac" --only docket-herdr -AppleShowScrollBars Always >/dev/null
  for look in light dark; do
    cp "$t/mac/mac-docket-herdr-$look.png" "$images/mac-fleet-pen-$look.png" && echo "wrote docs/images/mac-fleet-pen-$look.png"
  done
else
  echo "skipped Wheelhouse.app's shots: they need Xcode 26 (Swift 6.2)"
fi

# The Studio asleep: its hub stops, and the MacBook Pro hears nothing for 30 s.
stop studio
until_ "the MacBook Pro doesn't show the Studio asleep" sh -c "curl -fsS -H 'x-wheelhouse: 1' $mbp_url/api/state | jq -e '.presence[] | select(.node == \"studio\") | .awake | not'"
sleep 1
for look in light dark; do
  shot "$mbp_url/#/inbox" "$images/fleet-asleep-$look.png" "$look" desktop
done
shoot
