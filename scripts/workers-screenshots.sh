#!/usr/bin/env bash
# Render the fleet's control plane and worker screenshots (getwheelhouse.dev's
# fleet pages: workers, runs, a Mac that sleeps) from a made-up pair of Macs,
# so nothing of yours shows up in them: two hubs on this Mac, side by side,
# as a Mac Studio's (node studio, dockets S-, the control plane) and a
# MacBook Pro's (its worker, mbp) would be, each with its own HOME, state,
# keys, port, stand-in Rex, and a stand-in for scutil that names it.
#
# - The MacBook Pro enrolls as the Studio's worker as docs/fleet/workers
#   says: wh workers invite mbp on the Studio, then wh worker enroll on the
#   MacBook Pro with the one-use code, piped in. A pool, mac, holds it.
# - The Studio places runs: "Retry failed webhook deliveries" on mbp, in a
#   Git workspace of acme/api, whose agent asks to run the webhook tests;
#   "Reindex products after the catalog import" on the Studio itself.
# - A Build on the Studio reaches its gate: its push and pull request wait
#   for your approval, held by the publisher.
# - Then the MacBook Pro's hub stops, as its lid closes, and the Studio shows
#   it unreachable, with its run still running.
#
# Its agents are stand-ins (scripts/fake-rex plays each run's wrapper); its
# GitHub is scripts/fake-gh, and a local bare origin. Nothing touches your
# Rex, Herdr, hub, Tailscale, GitHub, Linear, Keychain or ~/.config, and no
# push is sent (WH_PUSH_SINK). Needs jq, git, LuaJIT, Node 22 or later, uv
# (for Playwright WebKit) and, for Wheelhouse.app's shots, Xcode 26.
#
#   scripts/workers-screenshots.sh           # render the screenshots
#   scripts/workers-screenshots.sh --serve   # keep both hubs running: the
#                                            # Studio's app at
#                                            # http://127.0.0.1:7471, the
#                                            # MacBook Pro's at :7472
#                                            # (Ctrl-C stops them)
#   scripts/workers-screenshots.sh --names   # every shot this takes, by name
#
# SHOTS takes only the web shots whose names (docs/images, without .png)
# match its comma-separated globs; MAC_SHOTS only Wheelhouse.app's, by name
# (workers, pools, run, run-inbox, effects). With only one of them set, only
# that kind is shot.
# jq programs are single-quoted on purpose: $b and the like are jq's.
# shellcheck disable=SC2016
set -euo pipefail
# Wheelhouse.app's shots: its snapshot's name, and the name in docs/images.
mac_all="workers,pools,run,run-inbox,effects"
mac_snap() { # name: the app's own snapshot it is
  case $1 in
    workers) echo settings-workers ;;
    pools) echo settings-pools ;;
    run) echo run-detail ;;
    run-inbox) echo inbox-attention ;;
    effects) echo effects ;;
  esac
}
mode=""
case "${1:-}" in
  --serve) mode=serve ;;
  --names)
    for look in light dark; do
      printf '%s\n' "fleet-workers-$look" "fleet-invite-$look" "fleet-start-on-$look" "fleet-run-$look" "fleet-run-detail-$look" \
        "fleet-run-inbox-$look" "fleet-run-asleep-$look" "fleet-run-asleep-inbox-$look" "fleet-pools-$look" "fleet-effects-$look" \
        "phone-fleet-run-inbox-$look" "phone-fleet-start-on-$look"
    done
    for n in ${mac_all//,/ }; do printf 'mac-fleet-%s-light\nmac-fleet-%s-dark\n' "$n" "$n"; done
    exit 0
    ;;
  "") ;;
  *) echo "usage: $0 [--serve | --names]" >&2; exit 2 ;;
esac
only="${SHOTS:-}"
mac_only="${MAC_SHOTS:-}"
if [ -n "$only" ] && [ -z "$mac_only" ]; then mac_only=none; fi
if [ -n "$mac_only" ] && [ -z "$only" ]; then only=none; fi
[ "$only" = all ] && only=""
[ "$mac_only" = all ] && mac_only=""
[ -n "$mac_only" ] || mac_only=$mac_all

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
images="$root/docs/images"
# Under /tmp, never a per-user temp folder, and its links resolved: git and
# the hub name folders by where they really are.
t=$(cd "$(mktemp -d /tmp/wh-wk.XXXXXX)" && pwd -P)
port=${PORT:-7470}
pids=()
cleanup() {
  for p in "${pids[@]:-}"; do
    [ -n "$p" ] && kill "$p" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  # fake-rex's played wrappers poll a hub's socket in the background: stopped
  # too, by the sockets only these hubs use.
  for h in studio mbp; do
    [ -f "$t/$h/sock" ] || continue
    pkill -f -- "--socket $(cat "$t/$h/sock")" 2>/dev/null || true
    rm -f "$(cat "$t/$h/sock")"
  done
  sleep 1
  rm -rf "$t" 2>/dev/null || { sleep 2; rm -rf "$t"; }
}
trap cleanup EXIT
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  for h in studio mbp; do
    printf '\n%s log:\n' "$h" >&2
    tail -20 "$t/$h/hub.log" >&2 || true
  done
  exit 1
}
until_() { # what command...
  local what=$1
  shift
  for _ in $(seq 120); do
    "$@" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$what"
}

"$here/web-build.sh" >/dev/null
cargo build --release --quiet --manifest-path "$root/Cargo.toml"
wh="$root/target/release/wh"
mkdir -p "$images"
command -v luajit >/dev/null || [ -x /opt/homebrew/bin/luajit ] || fail "the Build's shots need LuaJIT (brew install luajit)"

unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT REX_SERVER HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS WH_RUNTIME WH_FAULT LINEAR_API_KEY
export WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_TAILSCALE=/usr/bin/false \
  WH_HC=/usr/bin/false WH_HERDR_APP=/usr/bin/false WH_RUNTIME=rex

# --- Two Macs ----------------------------------------------------------------
macs=(studio mbp)
name_of() { case $1 in mbp) echo "MacBook Pro" ;; studio) echo "Mac Studio" ;; esac; }
host_of() { case $1 in mbp) echo "macbook-pro" ;; studio) echo "mac-studio" ;; esac; }
port_of() { case $1 in studio) echo $((port + 1)) ;; mbp) echo $((port + 2)) ;; esac; }
base() { printf 'http://127.0.0.1:%s' "$(port_of "$1")"; }
api() { curl -fsS --max-time 20 -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
# git with none of your config: its HOME is the world's.
gitq() { HOME="$t" GIT_CONFIG_NOSYSTEM=1 git -c user.name="You" -c user.email=you@example.invalid -c commit.gpgsign=false -c init.defaultBranch=main "$@"; }

# acme/api and acme/storefront: bare origins (the publisher pushes to them,
# WH_GIT_BASE), cloned on each Mac in ~/code.
origin=$t/origin
seed() { # repo files-script
  local r=$1 s=$t/seed/$1
  gitq init -q --bare "$origin/acme/$r.git"
  gitq clone -q "$origin/acme/$r.git" "$s" 2>/dev/null
  (cd "$s" && eval "$2")
  gitq -C "$s" add -A
  gitq -C "$s" commit -q -m "Start"
  gitq -C "$s" push -q origin HEAD:main
}
seed api 'mkdir -p src/webhooks && printf "export async function deliver(event) {\n  return post(event.url, event.body);\n}\n" >src/webhooks/deliver.ts && printf "# acme/api\n" >README.md'
seed storefront 'mkdir -p src/search && printf "export const rank = (hits) => hits;\n" >src/search/rank.ts && printf "# acme/storefront\n" >README.md'
SHA=$(gitq -C "$t/seed/api" rev-parse HEAD)
SHA_S=$(gitq -C "$t/seed/storefront" rev-parse HEAD)

# The stand-ins, by a link in the world: Settings shows where its Rex and gh
# are, and that's never a folder of yours.
mkdir -p "$t/bin"
ln -s "$here/fake-rex" "$t/bin/rex"
ln -s "$here/fake-gh" "$t/bin/gh"
for h in "${macs[@]}"; do
  d=$t/$h
  mkdir -p "$d/home/code" "$d/bin" "$d/gh"
  printf '%s' "$(mktemp -u /tmp/wh-wk.XXXX).sock" >"$d/sock"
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
  for r in api storefront; do
    gitq clone -q "$origin/acme/$r.git" "$d/home/code/acme-$r" 2>/dev/null
  done
  # Each Mac's clones, by repo: where its worker makes a run's Git workspace.
  cat >"$d/review.lua" <<EOF
return {
  repos = {
    ["acme/api"] = { checkout = "$d/home/code/acme-api" },
    ["acme/storefront"] = { checkout = "$d/home/code/acme-storefront" },
  },
}
EOF
  jq -n --arg home "$d/home" --arg id "host-$h" '{home: $home, host_id: $id, instance_id: "rex-boot-1", pasted: [], keys: [], focused: [],
    listeners: [{endpoint: "unix:///tmp/rex.sock", transport: "unix"}], sessions: []}' >"$d/rex.json"
  printf 'you\n' >"$d/gh/login"
  printf '[]' >"$d/gh/prs.json"
done
echo '{"fleet": {"node": "studio", "prefix": "S"}, "execution": {"slots": 4}}' >"$t/studio/settings.json"
echo '{}' >"$t/mbp/settings.json"
# The Studio's Build: acme/api, its push gate Ask, so the publisher's writes
# wait for you.
cat >"$t/studio/build.lua" <<EOF
return {
  repos = {
    ["acme/api"] = { checkout = "$t/studio/home/code/acme-api", checks = { test = "true" } },
  },
  gates = { plan = "auto", push = "ask" },
  prereview = { reviewers = {} },
  pr = { draft = true, reviewers = { "dana" } },
}
EOF
echo 'return {}' >"$t/mbp/build.lua"

# As each Mac, from a shell on it.
as() { # mac command...
  local d=$t/$1
  shift
  ${exec_as:+exec} env HOME="$d/home" USER=you PATH="$d/bin:$PATH" WH_STATE="$d/state" WH_SOCKET="$(cat "$d/sock")" WH_HTTP="127.0.0.1:$(port_of "${d##*/}")" \
    WH_SETTINGS="$d/settings.json" WH_REX="$t/bin/rex" WH_WORLD="$d/rex.json" \
    WH_REVIEW_CONFIG="$d/review.lua" WH_BUILD_CONFIG="$d/build.lua" WH_BUILD_DATA="$d/build" WH_REVIEW_DATA="$d/review" \
    WH_GH="$t/bin/gh" WH_FAKE_GH="$d/gh" WH_GIT_BASE="$origin" WH_BUILD_POLL_SECONDS=2 \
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
# Change a Mac's Rex world as fake-rex does: one writer at a time.
world() { # mac [jq options] filter
  local d=$t/$1
  shift
  until mkdir "$d/rex.json.lock" 2>/dev/null; do sleep 0.05; done
  jq "$@" "$d/rex.json" >"$d/rex.tmp" && mv "$d/rex.tmp" "$d/rex.json"
  rmdir "$d/rex.json.lock"
}
now() { date -u +%Y-%m-%dT%H:%M:%SZ; }
run_json() { as studio "$wh" run show "$1" --json; }
mk() { api -X POST "$(base studio)/api/dockets" -d "$(jq -nc --arg t "$1" '{title: $t}')" | jq -r .docket; }

for h in "${macs[@]}"; do HOME="$t/$h/home" "$wh" hooks install >/dev/null; done
for h in "${macs[@]}"; do start "$h"; done

# --- The Studio's week -----------------------------------------------------------
n=0
for title in "Nightly backups to the archive bucket" "Profile the search index build" "Load test the checkout API" \
  "Benchmark the image resizer" "Session cookies: SameSite=Lax"; do
  n=$((n + 1))
  d=$(mk "$title")
  as studio "$wh" set "$d" --status "done" >/dev/null
done

# --- The MacBook Pro enrolls -----------------------------------------------------
as studio "$wh" pools set mac --description "The Macs" --projects 'acme/*' >/dev/null || fail "wh pools set mac"
inv=$(as studio "$wh" workers invite mbp --projects 'acme/*' --slots 4 --pool mac --json) || fail "wh workers invite mbp: $inv"
code=$(jq -r .code <<<"$inv")
printf '%s\n' "$code" | as mbp "$wh" worker enroll --server "$(base studio)" --code - --name mbp >"$t/enroll.txt" 2>&1 || fail "wh worker enroll: $(cat "$t/enroll.txt")"
mbp_ready() { as studio "$wh" workers show mbp --json | jq -e '.observation.quality == "current" and .state == "active" and (.capabilities.workspace.repos | index("acme/api") != null)'; }
until_ "mbp didn't register with the Studio" mbp_ready
# The Studio's own worker runs acme/* too.
as studio "$wh" workers grant studio --projects 'acme/*' --roles agent,builder,checker,reviewer,helper >/dev/null || fail "wh workers grant studio"
studio_ready() { as studio "$wh" workers show studio --json | jq -e '.observation.quality == "current" and (.capabilities.workspace.repos | index("acme/api") != null)'; }
until_ "the Studio's own worker isn't ready" studio_ready

# --- Runs ------------------------------------------------------------------------
# On mbp, in a Git workspace of acme/api: its agent at work, then asking.
r=$(as studio "$wh" run start --on mbp --repo acme/api --head "$SHA" --title "Retry failed webhook deliveries" --json \
  "Retry webhook deliveries that fail with a 5xx or time out: 3 times, 1s, 2s and 4s, with jitter. A 4xx fails at once.") || fail "the run on mbp: $r"
RUN=$(jq -r .run.run <<<"$r")
P=$(jq -r .run.docket <<<"$r")
run_on() { [ "$(run_json "$1" | jq -r '.status + " " + (.attempts[-1].observation.quality // "")')" = "running current" ]; }
until_ "$P's run doesn't run on mbp" run_on "$RUN"
as studio "$wh" intent "$P" - >/dev/null <<'EOF'
A flaky endpoint shouldn't lose events: a 5xx or a timeout is retried with backoff, and a 4xx stops at once.

## Acceptance

- [ ] Up to 3 retries, with backoff and jitter
- [ ] Each retry logged with its attempt number
- [ ] A delivery that gives up goes to the dead-letter queue
EOF
as studio "$wh" note "$P" "Backoff is 1s, 2s, 4s, each times a jitter of 0.5 to 1.5." >/dev/null
# On the Studio itself, in a folder there.
r=$(as studio "$wh" run start --docket "$(mk "Reindex products after the catalog import")" -C "$t/studio/home/code/acme-storefront" --json \
  "Reindex the products once the nightly catalog import finishes, then check the search counts.") || fail "the run on the Studio: $r"
HRUN=$(jq -r .run.run <<<"$r")
until_ "the Studio's own run doesn't run" run_on "$HRUN"
# Waiting to start: a docket with no agent yet, to start one from the app.
Q=$(mk "Search ranking for partial SKUs")
as studio "$wh" intent "$Q" - >/dev/null <<'EOF'
Partial SKU searches ("AC-12") rank exact prefixes below fuzzy matches. Exact prefixes first, then fuzzy ones by score.
EOF

block_of() { run_json "$1" | jq -r '.attempts[-1].binding.block'; }
B=$(block_of "$RUN")
HB=$(block_of "$HRUN")
records() { # mac block records-json
  world "$1" --arg b "$2" --argjson r "$3" '(.sessions[]?.windows[]?.blocks[]? | select(.block_id == $b) | .records) = $r'
}
records studio "$HB" "$(jq -nc --arg at "$(now)" '[{id: "rec-h1", state: "working", app: "claude-code", updated_at: $at}]')"
# mbp's agent asks to run the webhook tests.
records mbp "$B" "$(jq -nc --arg at "$(now)" '[{id: "perm-1", state: "blocked", kind: "permission", app: "claude-code", msg: "Bash: pnpm test --filter webhooks", updated_at: $at}]')"
has_prompt() { api "$(base studio)/api/state" | jq -e --arg r "$RUN" '.attention | any(.kind == "prompt" and .run == $r and .worker == "mbp")'; }
until_ "the Studio's Inbox has no prompt from mbp" has_prompt
sleep 2

if [ "$mode" = serve ]; then
  echo "The Studio's app at $(base studio), the MacBook Pro's at $(base mbp); $P runs on mbp, and asks (Ctrl-C stops them)"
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
# Wheelhouse.app against the Studio: the app's own snapshots (kept behind your
# windows; the app never takes the keyboard), each copied to its name here.
mac_built=""
mac_shoot() { # name...
  local n want=() snaps=()
  [ "$mac_only" = none ] && return 0
  for n in "$@"; do
    case ",$mac_only," in *",$n,"*) want+=("$n"); snaps+=("$(mac_snap "$n")") ;; esac
  done
  [ ${#want[@]} -gt 0 ] || return 0
  if ! grep -qE "Swift version (6\.[2-9]|[7-9])" <<<"$(swift --version 2>/dev/null)"; then
    echo "skipped Wheelhouse.app's shots: they need Xcode 26 (Swift 6.2)"
    return 0
  fi
  [ -n "$mac_built" ] || { (cd "$root/mac" && swift build -c release --product Wheelhouse >/dev/null); mac_built=1; }
  rm -rf "$t/mac" && mkdir -p "$t/mac"
  WH_APP_HUB="$(base studio)" WH_SNAP_RUNS_DOCKET="$P" WH_SNAP_RUN_ID="$RUN" \
    "$root/mac/.build/release/Wheelhouse" --snapshot "$t/mac" --only "$(IFS=,; echo "${snaps[*]}")" -AppleShowScrollBars Always >/dev/null
  for n in "${want[@]}"; do
    for look in light dark; do
      cp "$t/mac/mac-$(mac_snap "$n")-$look.png" "$images/mac-fleet-$n-$look.png" && echo "wrote docs/images/mac-fleet-$n-$look.png"
    done
  done
}
studio_url=$(base studio)
mbp_id=$(as studio "$wh" workers show mbp --json | jq -r .worker)
docket_js='(async () => { const seg = [...document.querySelectorAll(".docket-seg button")].find(b => b.textContent.trim() === "Docket"); if (seg && !seg.classList.contains("on")) { seg.click(); await new Promise(r => setTimeout(r, 450)); } })()'
# The run's detail, opened from its docket: the focus off its first button.
run_js='(async () => { const seg = [...document.querySelectorAll(".docket-seg button")].find(b => b.textContent.trim() === "Docket"); if (seg && !seg.classList.contains("on")) { seg.click(); await new Promise(r => setTimeout(r, 450)); } await new Promise(r => setTimeout(r, 600)); document.activeElement?.blur(); })()'
blur_js='(async () => { await new Promise(r => setTimeout(r, 300)); document.activeElement?.blur(); })()'
# Start an agent on a docket, in a Git workspace of acme/storefront, on mbp.
start_js=$(
  cat <<JS
(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const seg = [...document.querySelectorAll(".docket-seg button")].find(b => b.textContent.trim() === "Docket");
  if (seg && !seg.classList.contains("on")) { seg.click(); await sleep(450); }
  // On a phone, Start an agent is in the docket's inspector.
  const startBtn = () => [...document.querySelectorAll("button")].find(b => b.textContent.includes("Start an agent") && b.offsetParent);
  if (!startBtn()) { document.querySelector(".m-icon")?.click(); await sleep(600); }
  startBtn()?.click();
  await sleep(700);
  [...document.querySelectorAll(".where-ws-seg button")].find(b => b.textContent.trim() === "Git repo")?.click();
  await sleep(400);
  const setv = (el, v) => { if (!el) return; Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(el, v); el.dispatchEvent(new Event("input", { bubbles: true })); };
  const repoChip = [...document.querySelectorAll(".where-chip")].find(b => b.textContent.trim() === "acme/storefront");
  if (repoChip) { repoChip.click(); } else { setv(document.getElementById("where-repo"), "acme/storefront"); }
  await sleep(600);
  if (document.getElementById("where-head")) setv(document.getElementById("where-head"), "$SHA_S");
  await sleep(300);
  const sheet = document.querySelector(".where-sheet-trigger");
  if (sheet) { sheet.click(); await sleep(500); }
  [...document.querySelectorAll(".where-target-list [role=radio]")].find(b => b.textContent.includes("mbp"))?.click();
  await sleep(500);
  if (sheet) { sheet.click(); await sleep(500); }
  await sleep(900);
  document.activeElement?.blur();
})()
JS
)
# Invite a Mac: its form, filled in, before the code is made.
invite_js='(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  [...document.querySelectorAll("#set-workers button")].find(b => b.textContent.trim() === "Invite a Mac")?.click();
  await sleep(500);
  const setv = (el, v) => { Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(el, v); el.dispatchEvent(new Event("input", { bubbles: true })); };
  const inputs = document.querySelectorAll(".worker-invite input.run-input");
  setv(inputs[0], "mini");
  setv(inputs[1], "acme/*");
  await sleep(200);
  [...document.querySelectorAll(".worker-invite .run-check")].find(l => l.textContent.trim() === "mac")?.querySelector("input")?.click();
  await sleep(300);
  document.activeElement?.blur();
  document.getElementById("set-workers")?.scrollIntoView({ block: "start" });
  await sleep(300);
})()'
for look in light dark; do
  shot "$studio_url/#/settings/workers/$mbp_id" "$images/fleet-workers-$look.png" "$look" desktop
  shot "$studio_url/#/settings/workers" "$images/fleet-invite-$look.png" "$look" desktop "$invite_js"
  shot "$studio_url/#/settings/pools" "$images/fleet-pools-$look.png" "$look" desktop
  shot "$studio_url/#/d/$Q" "$images/fleet-start-on-$look.png" "$look" desktop "$start_js"
  shot "$studio_url/#/d/$Q" "$images/phone-fleet-start-on-$look.png" "$look" phone "$start_js"
  shot "$studio_url/#/d/$P" "$images/fleet-run-$look.png" "$look" desktop "$docket_js"
  shot "$studio_url/#/d/$P/run/r1" "$images/fleet-run-detail-$look.png" "$look" desktop "$run_js"
  shot "$studio_url/#/inbox" "$images/fleet-run-inbox-$look.png" "$look" desktop
  shot "$studio_url/#/inbox" "$images/phone-fleet-run-inbox-$look.png" "$look" phone
done
shoot
mac_shoot workers pools run run-inbox

# --- mbp asleep: its hub stops, as when its lid closes ------------------------------
stop mbp
pkill -f -- "--socket $(cat "$t/mbp/sock")" 2>/dev/null || true
unreachable() { [ "$(run_json "$RUN" | jq -r '.status + " " + (.attempts[-1].observation.quality // "")')" = "running unreachable" ]; }
until_ "the Studio doesn't show $P's run unreachable" unreachable
sleep 2
for look in light dark; do
  shot "$studio_url/#/d/$P" "$images/fleet-run-asleep-$look.png" "$look" desktop "$docket_js"
  shot "$studio_url/#/inbox" "$images/fleet-run-asleep-inbox-$look.png" "$look" desktop
done
shoot

# --- A Build at its gate: the publisher's writes wait for you ------------------------
say_in() { mkdir -p "$1/.tmp"; printf '%s\n' "$2" >"$1/.tmp/$3"; }
phase_is() { api "$studio_url/api/build" | jq -e --arg d "$1" --arg p "$2" '.tasks[] | select(.docket == $d and .phase == $p)'; }
role_cwd() { # docket role input-file: the running role's pane folder, once its brief is there
  local bid cwd
  bid=$(api "$studio_url/api/v1/runs?docket=$1" | jq -r --arg k "$2" '[.runs[] | select(.role.kind == $k and .status == "running")][0].attempts[-1].binding.block // empty')
  [ -n "$bid" ] || return 1
  cwd=$(jq -r --arg b "$bid" '.sessions[].windows[].blocks[] | select(.block_id == $b) | .cwd // empty' "$t/studio/rex.json")
  [ -n "$cwd" ] && [ -f "$cwd/$3" ] && printf '%s\n' "$cwd"
}
wait_cwd() { until_ "$1's $2 didn't start" role_cwd "$@"; role_cwd "$@"; }
E=$(mk "Paginate the orders export")
api -X POST "$studio_url/api/dockets/$E/intent" -d '{"body": "The orders export times out past 50,000 orders: page it, 1,000 at a time.\n\n## Acceptance\n- [ ] The export pages 1,000 orders at a time"}' >/dev/null
api -X POST "$studio_url/api/build/start" -d "$(jq -nc --arg d "$E" '{from: $d, repo: "acme/api"}')" >/dev/null || fail "the Build didn't start"
until_ "$E's Build isn't planning" phase_is "$E" planning
wt=$(wait_cwd "$E" builder .tmp/inputs/brief/plan.md)
mkdir -p "$wt/.tmp"
cat >"$wt/.tmp/plan.md" <<'PLAN'
## Intent
Page the orders export, 1,000 orders at a time.

## Acceptance
- [ ] The export pages 1,000 orders at a time

## Approach
A cursor on the order ID, with a test of a 2,500-order export.

## Out of scope
- The CSV's columns
PLAN
say_in "$wt" PLAN_READY status.txt
until_ "$E's Build isn't building" phase_is "$E" building
wt=$(wait_cwd "$E" builder .tmp/inputs/brief/build.md)
mkdir -p "$wt/src/orders"
printf 'export const PAGE = 1000;\n' >"$wt/src/orders/export.ts"
gitq -C "$wt" add src/orders/export.ts
gitq -C "$wt" commit -q -m "Page the orders export"
printf '{"title": "Page the orders export", "body": "Pages the orders export 1,000 at a time, with a cursor on the order ID.", "draft": true}\n' >"$wt/.tmp/pr.json"
say_in "$wt" BUILT status.txt
until_ "$E's Build isn't checking" phase_is "$E" checking
cn=$(api "$studio_url/api/build" | jq -r --arg d "$E" '.tasks[] | select(.docket == $d) | .check_n')
cwt=$(wait_cwd "$E" checker .tmp/inputs/brief/check.md)
mkdir -p "$cwt/.tmp/check"
jq -nc '{verdict: "pass", summary: "The export pages 1,000 at a time; its test covers 2,500 orders.", findings: []}' >"$cwt/.tmp/check/check-$cn.json"
say_in "$cwt" CHECKED checker-status.txt
until_ "$E's Build didn't reach its gate" phase_is "$E" open_gate
proposed() { as studio "$wh" effect ls --docket "$E" --json | jq -e '[.effects[] | select(.state == "proposed")] | length > 0'; }
until_ "$E has no write waiting for approval" proposed
EFF=$(as studio "$wh" effect ls --docket "$E" --json | jq -r '[.effects[] | select(.state == "proposed" and .kind == "push")][0].effect // [.effects[] | select(.state == "proposed")][0].effect')
sleep 2
for look in light dark; do
  shot "$studio_url/#/effects/$EFF" "$images/fleet-effects-$look.png" "$look" desktop "$blur_js"
done
shoot
mac_shoot effects
