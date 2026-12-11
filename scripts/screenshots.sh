#!/bin/bash
# Render the README's screenshots and the GitHub social preview card from a
# made-up world, so nothing of yours shows up in them:
#
# - Rex sessions "acme-api" and "storefront" with agents: one at work on
#   webhook retries, one asking to run the checkout tests, one failed, some
#   finished; and a Herdr space "acme-web" beside them, with a Codex at work
#   on the landing page and a Claude Code asking to run the a11y tests;
# - their prompts and replies, played through the same hooks Claude Code
#   calls; an intent with acceptance; files kept with a docket; a message
#   to you with options;
# - Review history for acme/storefront, imported from a made-up
#   rex-reviewer ledger;
# - acme/api's memory: people's and agents' notes, one waiting on a change,
#   one held for untrusted input, handed to the agents by their prompts.
#
# The hub follows that world through scripts/fake-rex and scripts/fake-hc, with its own HOME,
# state, socket and port; GitHub and Linear are stand-ins and nothing
# notifies. Your own Rex, hub and config are left alone. Needs jq, Node 22
# or later, and uv (for Playwright WebKit). Run it again after changing a layout; then
# upload docs/images/social-preview.png in the repo's Settings, under
# Social preview.
#
#   scripts/screenshots.sh           # render the screenshots
#   scripts/screenshots.sh --serve   # keep the made-up world's hub running
#                                    # at http://127.0.0.1:7438 (Ctrl-C stops it)
#   scripts/screenshots.sh --again   # shoot again from the world --serve keeps,
#                                    # without making it again: seconds, not minutes
#
# To work on one view: run --serve once, then, after each change,
#
#   SHOTS='traffic-*' scripts/screenshots.sh --again       # its web shots
#   MAC_SHOTS=traffic scripts/screenshots.sh --again       # its Mac shots
#
# The world serves the web app from web/dist, and --again builds it first,
# so a change to the app shows without making the world again; a change to
# the hub needs a new --serve, and --again says so.
#
# SHOTS takes the web shots whose names (docs/images, without .png) match
# its comma-separated globs, such as 'traffic-*,phone-traffic-*';
# SHOTS=images takes the shots of images shared with agents. MAC_SHOTS
# takes Wheelhouse.app's shots by name (docket,inbox,…). With only one of
# them set, only that kind is shot; set the other to "all" for all of it.
# The rest of docs/images stays as it is. Web shots render SHOT_JOBS at a
# time (scripts/shot.py), and Wheelhouse.app's alongside them.
set -euo pipefail
serve=""
again=""
names=""
case "${1:-}" in
  --serve) serve=1 ;;
  --again) again=1 ;;
  --names) names=1 ;;
  "") ;;
  *) echo "usage: $0 [--serve | --again | --names]" >&2; exit 2 ;;
esac
# Wheelhouse.app's shots, each in both looks: docs/images/mac-NAME-LOOK.png.
mac_all="docket,inbox,chat,reviews,board,display,saved-views,record,quick,shortcuts,window,menubar,verify,settings-orders,settings-agents,settings-guides,settings-setup,agents,docket-herdr,images,memory,memory-map,docket-memory,traffic"
only="${SHOTS:-}"
mac_only="${MAC_SHOTS:-}"
if [ -n "$only" ] && [ -z "$mac_only" ]; then mac_only=none; fi
if [ -n "$mac_only" ] && [ -z "$only" ]; then only=none; fi
[ "$only" = all ] && only=""
[ "$mac_only" = all ] && mac_only=""
# The social preview card isn't one of shot.py's: SHOTS names it apart.
social=""
[ -z "$only" ] && social=1
case ",$only," in
  *,social-preview,*)
    social=1
    only=$(printf %s ",$only," | sed 's/,social-preview,/,/g; s/^,//; s/,$//')
    [ -n "$only" ] || only=none
    ;;
esac

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
images="$root/docs/images"
real_home="$HOME"
shot_py() {
  HOME="$real_home" uv run -q --with playwright --with pillow python -I "$here/shot.py" "$@"
}
if [ -n "$names" ]; then
  # Every shot this takes, by its name in docs/images (without .png).
  shot_py --names
  for n in ${mac_all//,/ }; do printf 'mac-%s-light\nmac-%s-dark\n' "$n" "$n"; done
  echo social-preview
  exit 0
fi
# Use /tmp (not $TMPDIR under /private/var/folders) so no per-user temp path
# can appear in Hub settings or agent prompts.
port=${PORT:-7438}
base="http://127.0.0.1:$port"
# Where --serve says which world it keeps, for --again: in this checkout's
# .tmp (git ignores it), never a guessable name in /tmp, and read as data.
served="$root/.tmp/screenshots-world-$port"
api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }

# --- The shots ---------------------------------------------------------------

# The web app's shots and Wheelhouse.app's, side by side, from the world at
# $base. Every docket and memory they need is found by what it is, so this
# works the same on a world just made and on one --serve keeps.
take_shots() {
  local W L short review web_pid="" mac_pid="" rc=0
  W=$(api "$base/api/state" | jq -r '.dockets[] | select(.agent.pane == "webhooks") | .id')
  L=$(api "$base/api/state" | jq -r '.agents[] | select(.block == "herdr:t1") | .docket')
  short=$(api "$base/api/memory?repo=acme/api" | jq -r '(if type == "object" then .memories else . end)[] | select(.subject == "webhook-retries") | .id' | head -1)
  short=$(printf %s "${short#sha256:}" | cut -c1-12)
  # The Review docket, by its PR: its number moves as other dockets open first.
  review=$(api "$base/api/state" | jq -r '[.dockets[] | select(.title | test("storefront#212"))][0].id // empty')
  [ -n "$W" ] && [ -n "$L" ] || { echo "the made-up world at $base has no webhooks or landing docket" >&2; return 1; }

  # Each kind in a subshell of its own, so its exit status is its shots',
  # not sed's (pipefail).
  if [ "$only" != none ]; then
    (
      case $only in
        "") shot_py --world "$base" "$images" ;;
        images) shot_py --world "$base" "$images" --only images ;;
        *) shot_py --world "$base" "$images" --pick "$only" ;;
      esac 2>&1 | sed "s|$root/||"
    ) &
    web_pid=$!
  fi

  # Wheelhouse.app, against the same world: it renders its own windows (kept
  # behind yours; the app never takes the keyboard). Needs Xcode 26, and
  # screen recording for your terminal, as screencapture does.
  if [ "$mac_only" = none ]; then
    :
  elif swift --version 2>/dev/null | grep -qE "Swift version (6\.[2-9]|[7-9])"; then
    [ -n "$review" ] || { echo "no Review docket for storefront#212 in the made-up world" >&2; rc=1; }
    if [ "$rc" = 0 ]; then
      (
        (
          cd "$root/mac" && swift build -c release --product Wheelhouse >/dev/null
          WH_APP_HUB="$base" WH_SNAP_HERDR="$L" WH_SNAP_MEMORY="$short" WH_SNAP_GIVEN="$W" \
            WH_SNAP_REVIEW="$review" "$root/mac/.build/release/Wheelhouse" --snapshot "$images" \
            --only "${mac_only:-$mac_all}"
        ) 2>&1 | sed "s|$root/||"
      ) &
      mac_pid=$!
    fi
  else
    echo "skipped Wheelhouse.app's shots: they need Xcode 26 (Swift 6.2)"
  fi
  if [ -n "$web_pid" ]; then wait "$web_pid" || { echo "the web shots failed" >&2; rc=1; }; fi
  if [ -n "$mac_pid" ]; then wait "$mac_pid" || { echo "Wheelhouse.app's shots failed" >&2; rc=1; }; fi
  [ "$rc" = 0 ] || return "$rc"

  # The social preview card shows docket-dark.png, so render it after.
  if [ -n "$social" ]; then
    shot_py "file://$images/social-preview.html" "$images/social-preview.png" dark social >/dev/null
    echo "wrote docs/images/social-preview.png"
  fi
}

if [ -n "$again" ]; then
  [ -f "$served" ] || { echo "no world to shoot again: start one with scripts/screenshots.sh --serve${PORT:+ (PORT=$PORT)}" >&2; exit 1; }
  [ -O "$served" ] && [ ! -L "$served" ] || { echo "$served isn't yours: not reading it" >&2; exit 1; }
  demo=$(sed -n 's/^demo=//p' "$served" | head -1)
  [ -n "$demo" ] && [ -d "$demo" ] && [ -O "$demo" ] || { echo "the world in $served is gone: run scripts/screenshots.sh --serve again" >&2; exit 1; }
  demo_home="$demo/home"
  api "$base/api/state" >/dev/null 2>&1 || { echo "the world --serve kept at $base doesn't answer: start it again" >&2; exit 1; }
  mkdir -p "$images"
  # A change to the hub needs a world made by the changed hub: starting the
  # same world's hub again would follow its panes again and change it.
  changed=$(cd "$root" && find src build.rs Cargo.toml Cargo.lock -newer "$demo/started" -print 2>/dev/null | head -3)
  if [ -n "$changed" ]; then
    echo "the hub changed since --serve made this world ($(echo $changed)...): stop it and run scripts/screenshots.sh --serve again" >&2
    exit 1
  fi
  # The world serves the app from web/dist (WH_SHOT_WEB_DIR): build it, so a
  # change shows.
  "$here/web-build.sh" >/dev/null
  # As the world was made: paths under its HOME show as ~ in the Mac app.
  export HOME="$demo_home"
  take_shots
  exit 0
fi

demo=$(cd "$(mktemp -d /tmp/wh-demo.XXXXXX)" && pwd -P)
hub=""
cleanup() {
  if [ -n "$hub" ]; then
    kill "$hub" 2>/dev/null || true
    wait "$hub" 2>/dev/null || true
  fi
  [ -n "$serve" ] && rm -f "$served"
  rm -rf "$demo"
}
trap cleanup EXIT

# When the hub was built, for --again: a source newer than this means a
# world made by an older hub.
touch "$demo/started"
"$here/web-build.sh" >/dev/null
cargo build --release --quiet --manifest-path "$root/Cargo.toml"
wh="$root/target/release/wh"
mkdir -p "$images" "$demo/home/code/acme-api" "$demo/home/code/storefront" "$demo/home/code/acme-web" "$demo/state"
# Herdr has nothing open until the Rex agents have their dockets, so their
# numbers stay the same (the Mac app's shots pick dockets by number).
# Another machine each, for the start pickers' Host row: Herdr's dgx, and
# the Rex host studio (a shell open there, for its folders to be read).
mkdir -p "$demo/dgx/git/acme-ml/.git" "$demo/dgx/git/datasets" "$demo/studio/git/acme-api/.git" "$demo/studio/git/acme-web/.git" "$demo/studio/git/notes" "$demo/studio/Downloads"
jq -n --arg dgx "$demo/dgx" '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0, machines: [{name: "dgx", home: $dgx}]}' >"$demo/hc.json"
# acme/api is a real checkout, with checks the hub can run (Verify).
(
  cd "$demo/home/code/acme-api"
  git init --quiet -b main && git config user.email you@example.com && git config user.name You
  printf '#!/bin/sh\necho "webhooks: 18 passed"\necho "checkout: 41 passed"\necho "Test Files  12 passed (12)"\n' >run-tests
  printf '#!/bin/sh\necho "src/deliver.ts:14:7  warning  Prefer a named constant for 250  no-magic-numbers" >&2\nexit 1\n' >lint
  chmod +x run-tests lint
  printf 'export function deliver() {}\n' >deliver.ts
  git add -A && git commit --quiet -m "chore: start"
  git remote add origin https://github.com/acme/api.git
)

# --- The world --------------------------------------------------------------

cat >"$demo/world.jq" <<'EOF'
# Times are in minutes before now.
def ago($m): (now - $m * 60) | floor | todate;
def pane($label; $cwd; $process; $records):
  {block_id: "block:\($label)", label: $label, cwd: $cwd, process: $process, records: $records};
def root($state; $app; $m): {state: $state, app: $app, updated_at: ago($m)};
{
  sessions: [
    {session_id: "session:acme-api", label: "acme-api", windows: [
      {window_id: "window:webhooks", label: "webhooks", blocks: [
        pane("webhooks"; $api; "claude"; [root("working"; "claude-code"; 2) + {msg: "Running the webhook tests"}]) + {screen: $webhooks},
        pane("checkout"; $api; "claude"; [root("blocked"; "claude-code"; 1) + {kind: "permission", msg: "Bash: pnpm test --filter checkout"}]) + {screen: $checkout}
      ]},
      {window_id: "window:data", label: "data", blocks: [
        pane("search"; $api; "codex"; [root("done"; "codex"; 6)]),
        pane("migrations"; $api; "codex"; [root("error"; "codex"; 9) + {msg: "Migration 0042 fails on the replica: column \"region\" already exists"}])
      ]}
    ]},
    {session_id: "session:storefront", label: "storefront", windows: [
      {window_id: "window:pricing", label: "pricing", blocks: [
        pane("pricing"; $store; "claude"; [root("idle"; "claude-code"; 14)]),
        pane("docs"; $store; "claude"; [root("done"; "claude-code"; 22)])
      ]}
    ]}
  ],
  home: $home,
  hosts: {studio: {home: $studio, pasted: [], keys: [], focused: [], sessions: [{session_id: "session:studio-dev", label: "dev", windows: [
    {window_id: "window:studio-shell", label: "shell", blocks: [pane("shell"; $studio; "zsh"; []) + {block_id: "block:studio-shell"}]}]}]}}
}
EOF
jq -n --rawfile webhooks "$here/screens/webhooks.txt" --rawfile checkout "$here/screens/checkout.txt" \
  --arg home "$demo/home" --arg api "$demo/home/code/acme-api" --arg store "$demo/home/code/storefront" --arg studio "$demo/studio" \
  -f "$demo/world.jq" >"$demo/world.json"

# GitHub, as a stand-in: you're "you", and no PR asks for you right now.
cat >"$demo/gh" <<'EOF'
#!/bin/bash
case "$*" in
  "api user"*) echo you ;;
  "api graphql"*) echo '{"data":{"viewer":{"login":"you"},"search":{"nodes":[]}}}' ;;
  *) echo "not in the demo: gh $*" >&2; exit 1 ;;
esac
EOF
chmod +x "$demo/gh"

# Review & Build configs live under the made-up HOME's ~/.config/wheelhouse/
# so Settings › Lua & files shows ~/.config/wheelhouse/{review,build}.lua.
mkdir -p "$demo/home/.config/wheelhouse" "$demo/bin"
cat >"$demo/home/.config/wheelhouse/review.lua" <<EOF
return { repos = { ["acme/api"] = { checkout = "$demo/home/code/acme-api" } }, reviewers = { "claude", { name = "codex", agent = "codex" } }, checker = "claude", post = "ask" }
EOF
# Build: acme/api's checks, which the hub runs itself.
cat >"$demo/home/.config/wheelhouse/build.lua" <<EOF
return { repos = { ["acme/api"] = { checkout = "$demo/home/code/acme-api",
  checks = { test = "./run-tests", lint = { run = "./lint", required = false } } } } }
EOF
ln -sf "$here/fake-rex" "$demo/bin/fake-rex"
ln -sf "$here/fake-hc" "$demo/bin/fake-hc"
ln -sf "$here/fake-listener" "$demo/bin/fake-listener"
mkdir -p "$demo/reviewer/repos/acme/storefront"
echo '{"schema": 1}' >"$demo/reviewer/state.json"
ago() { date -u -v-"$1"M +%Y-%m-%dT%H:%M:%SZ; }
round() { # n verdict risk blocking non_blocking minutes-ago
  jq -n --argjson n "$1" --arg v "$2" --arg r "$3" --argjson b "$4" --argjson nb "$5" --arg at "$(ago "$6")" --arg req "$(ago $(($6 + 40)))" \
    '{round: $n, verdict: $v, merge_risk: $r, blocking: $b, non_blocking: $nb, at: $at, requested_at: $req, started_at: $req, by: "you", trigger: "requested",
      reviewers: {claude: {drafted: 4, kept: 3, only: 1, effort: "high", tokens: 2100000}, codex: {drafted: 3, kept: 2, only: 1, effort: "high", tokens: 1700000}},
      tokens: {total: 3800000, input: 900000, output: 120000, cache_read: 2700000, cache_write: 80000}, url: "https://github.com/acme/storefront/pull/0"}'
}
jq -n --argjson h "[$(round 1 REQUEST_CHANGES high 2 1 700), $(round 2 APPROVE low 0 1 380)]" --arg at "$(ago 380)" \
  '{repo: "acme/storefront", pr: 205, round: 2, state: "cleaned", outcome: "merged", title: "Cache product images at the edge", author: "dana",
    url: "https://github.com/acme/storefront/pull/205", verdict: "APPROVE", merge_risk: "low", posted_at: $at, ended_at: $at,
    implementation: "Serves product images through the CDN with a 1-day cache and purges on upload.", history: $h}' \
  >"$demo/reviewer/repos/acme/storefront/pr-205.json"
jq -n --argjson h "[$(round 1 REQUEST_CHANGES medium 1 2 95)]" --arg at "$(ago 95)" \
  '{repo: "acme/storefront", pr: 212, round: 1, state: "posted", title: "Retry failed webhook deliveries with backoff", author: "sam",
    url: "https://github.com/acme/storefront/pull/212", verdict: "REQUEST_CHANGES", merge_risk: "medium", posted_at: $at,
    implementation: "Retries 5xx and timeouts up to 3 times with exponential backoff; 4xx fail at once.", history: $h}' \
  >"$demo/reviewer/repos/acme/storefront/pr-212.json"
jq -n --arg at "$(ago 12)" \
  '{repo: "acme/storefront", pr: 214, round: 0, state: "queued", title: "Discount rules for bundles", author: "dana",
    url: "https://github.com/acme/storefront/pull/214", requested_at: $at, trigger: "requested", history: []}' \
  >"$demo/reviewer/repos/acme/storefront/pr-214.json"

# --- The hub ----------------------------------------------------------------

# Memory by meaning needs the embedding model (`wh memory model`): yours,
# linked in read-only, when you have it. Without it the map is empty and
# memories are found by keywords.
model="${WH_STATE:-$HOME/.local/state/wheelhouse}/models"
if [ -d "$model/bge-small-en-v1.5" ]; then
  mkdir -p "$demo/state/models"
  ln -s "$model/bge-small-en-v1.5" "$demo/state/models/bge-small-en-v1.5"
fi

# Stand-in tailscale so the made-up world never queries your real tailnet or
# shows your Mac's DNS name or email in Setup.
cat >"$demo/fake-tailscale" <<'EOF'
#!/bin/sh
case "$1" in
  status)
    echo '{"BackendState":"Running","Self":{"DNSName":"mac.example.ts.net.","UserID":1},"User":{"1":{"LoginName":"you@example.com"}}}'
    ;;
  serve)
    if [ "$2" = status ]; then
      echo '{"Web":{"mac.example.ts.net:7500":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:7501"}}}}}'
    fi
    ;;
esac
EOF
chmod +x "$demo/fake-tailscale"

# Stand-in Keychain holding a fake Linear key so Setup shows it as saved in
# Keychain instead of a test-hub warning or an env-var lock.
mkdir -p "$demo/keychain"
printf '%s\n' 'demo' >"$demo/keychain/wheelhouse-linear"
chmod 600 "$demo/keychain/wheelhouse-linear"
unset WH_LINEAR_KEY LINEAR_API_KEY WH_CONFIG WH_REVIEW_CONFIG WH_BUILD_CONFIG WH_SETTINGS

export HOME="$demo/home" WH_STATE="$demo/state" WH_SOCKET="$demo/wh.sock" WH_HTTP="127.0.0.1:$port" \
  WH_TAILNET=off WH_TAILSCALE="$demo/fake-tailscale" WH_NOTIFY=off \
  WH_TEST_KEYCHAIN_DIR="$demo/keychain" WH_LINEAR_ENDPOINT=http://127.0.0.1:9 \
  WH_REX="$demo/bin/fake-rex" WH_WORLD="$demo/world.json" \
  WH_HC="$demo/bin/fake-hc" WH_HC_WORLD="$demo/hc.json" WH_HERDR_APP=/usr/bin/true \
  WH_GH="$demo/gh" \
  REX_REVIEWER_STATE_DIR="$demo/reviewer" WH_LISTENER="$demo/bin/fake-listener" USER=you \
  WH_MEMORY_LLM=off
# A world kept for --again serves the app from web/dist, so a rebuilt app
# shows. WH_SHOT_WEB_DIR, not WH_WEB_DIR: Settings doesn't list it, so the
# shots look as they do on any hub.
[ -n "$serve" ] && export WH_SHOT_WEB_DIR="$root/web/dist"
# Claude Code's hooks, in the made-up HOME, so the app shows them on. Never
# your own config, even when this runs inside Claude Code.
unset CLAUDE_CONFIG_DIR CODEX_HOME HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET
mkdir -p "$demo/home/.claude"
"$wh" hooks install >/dev/null
"$wh" serve >"$demo/hub.log" 2>&1 &
hub=$!
for _ in $(seq 60); do
  n=$(api "$base/api/state" 2>/dev/null | jq '[.dockets[] | select(.agent)] | length' 2>/dev/null || echo 0)
  [ "$n" -ge 6 ] && break
  sleep 0.5
done
[ "$n" -ge 6 ] || { echo "the demo hub didn't pick up its agents:" >&2; cat "$demo/hub.log" >&2; exit 1; }
docket() { api "$base/api/state" | jq -r --arg p "$1" '.dockets[] | select(.agent.pane == $p) | .id'; }
hook() { # pane (a Rex block's label, or herdr:tN) event payload
  local b=$1
  case $b in herdr:*) ;; *) b="block:$b" ;; esac
  api -X POST "$base/api/hook" -d "$(jq -n --arg b "$b" --arg e "$2" --argjson p "$3" '{event: $e, agent: "claude-code", block: $b, payload: $p}')" >/dev/null
}
# A prompt carries its pane's folder, as Claude Code's do: acme/api's get its memory.
prompt() {
  local cwd=""
  case $1 in webhooks | checkout | search | migrations) cwd="$demo/home/code/acme-api" ;; esac
  hook "$1" UserPromptSubmit "$(jq -n --arg t "$2" --arg s "s-${1#herdr:}" --arg c "$cwd" '{session_id: $s, prompt: $t} + (if $c == "" then {} else {cwd: $c} end)')"
}
reply() { hook "$1" Stop "$(jq -n --arg t "$2" '{last_assistant_message: $t}')"; sleep 4; }

for b in webhooks checkout pricing docs; do
  hook "$b" SessionStart "$(jq -n --arg s "s-$b" '{session_id: $s, source: "startup"}')"
done
# acme/api's memory, before the prompts, so they're handed some. Yours
# (no pane), then agents' (from their panes), one change waiting on yours,
# and one held for the untrusted input it came from.
remember() { api -X POST "$base/api/memory" -d "$(jq -n --arg r acme/api "$@" '$ARGS.named + {repo: $r} | if .cites then .cites |= split(",") else . end | if .taint then .taint |= [.] else . end')" | jq -r .id; }
remember --arg type decision --arg subject webhook-retries --arg summary "Retry a 5xx or a timeout 3 times with backoff and jitter; a 4xx is final" \
  --arg cites "docs/webhooks.md,D-41" --arg aka "webhooks lost when the endpoint is down; how many times do we resend" \
  --arg body "Webhook deliveries that fail with a 5xx or time out are retried 3 times, waiting 1s, 2s and 4s, each with up to 250 ms of jitter so one outage doesn't make every retry land at once. A 4xx is final: the endpoint said no, and resending won't change its mind. Each retry reuses the delivery id as its idempotency key ([[idempotency-keys]]), and is logged ([[retry-logging]]). Tested with the fake clock ([[fake-clock]])." >/dev/null
remember --arg type decision --arg subject idempotency-keys --arg summary "POSTs that create things take an Idempotency-Key, kept 24 hours" \
  --arg body "POST endpoints that create things take an \`Idempotency-Key\` header; the response is kept in Redis for 24 hours and replayed for the same key. Webhook retries send the delivery id as the key, so a receiver sees each event once." >/dev/null
pnpm=$(remember --arg type convention --arg subject pnpm-filter --arg summary "Run one package's tests with pnpm test --filter; the whole suite takes 9 minutes" \
  --arg aka "tests are slow; how do I run only the webhook tests" \
  --arg body "Run one package's tests with \`pnpm test --filter <package>\`, such as \`pnpm test --filter webhooks\`. The root \`pnpm test\` runs every package and takes about 9 minutes.")
remember --arg type convention --arg subject fake-clock --arg summary "Tests that wait use the fake clock in test/clock.ts, never real timers" \
  --arg body "Anything that waits (retries, timeouts, debounces) is tested with the fake clock in \`test/clock.ts\`: \`clock.advance(4000)\` instead of sleeping. Real timers made the webhook tests take 40 seconds and flake on CI." >/dev/null
remember --arg type gotcha --arg subject migrations-on-the-replica --arg summary "Add columns with IF NOT EXISTS: the replica may have them already" \
  --arg cites "D-38" --arg aka "migration fails on the replica: column already exists" \
  --arg body "Migrations run on the primary and reach the replica by replication, but a hotfix once added \`orders.region\` to the replica by hand. Write \`ADD COLUMN IF NOT EXISTS\`, and check the replica's schema before a migration that touches it." >/dev/null
remember --arg type convention --arg subject money-in-cents --arg summary "Money is integer cents (the Cents type), never floats" \
  --arg body "Money is integer cents everywhere, typed \`Cents\`. The pricing service sends prices as strings; parse them with \`Cents.parse\`, never \`parseFloat\`." >/dev/null
remember --arg type convention --arg subject problem-json-errors --arg summary "Errors are problem+json with a stable type URL; clients switch on type" \
  --arg body "Errors are RFC 9457 \`application/problem+json\` with a stable \`type\` URL under https://api.acme.dev/problems/. Clients switch on \`type\`, never on \`detail\`, which is for people and may change." >/dev/null
remember --arg type gotcha --arg subject openapi-is-generated --arg summary "docs/openapi.yaml is generated: edit the handlers' annotations" \
  --arg body "\`docs/openapi.yaml\` is generated from the handlers' annotations by \`pnpm openapi\`. A hand edit is overwritten by the next build." >/dev/null
remember --arg type preference --arg subject no-friday-deploys --arg summary "No deploys after 3 pm Pacific on Fridays" \
  --arg body "No production deploys after 3 pm Pacific on a Friday. Merging is fine; the deploy waits for Monday." >/dev/null
remember --arg type convention --arg subject retry-logging --arg summary "Each retry logs webhook.retry with attempt and delivery_id" --arg block block:webhooks \
  --arg body "Each webhook retry logs \`webhook.retry\` with \`attempt\` (1 to 3) and \`delivery_id\`. Support searches the logs by delivery id, so every line about a delivery carries it." >/dev/null
remember --arg type gotcha --arg subject cart-fixtures --arg summary "Build test carts with cartFrom(items): makeCart skips the tax lines" --arg block block:checkout \
  --arg aka "checkout totals off by the tax in tests after the cart refactor" \
  --arg body "Since the cart refactor, test carts come from \`cartFrom(items)\`. The old \`makeCart\` still exists but leaves out the tax lines, so totals come out short by the tax and the checkout tests fail on amounts." >/dev/null
remember --arg type convention --arg subject pnpm-filter --arg replaces "$pnpm" --arg block block:search \
  --arg summary "Run one package's tests with pnpm test --filter, with --run outside watch mode" \
  --arg body "Run one package's tests with \`pnpm test --filter <package> -- --run\`. Without \`--run\`, Vitest stays in watch mode and an agent's command never ends." >/dev/null
remember --arg type reference --arg subject public-rate-limit --arg taint "acme/api#88 review comment" --arg block block:migrations \
  --arg summary "The public API allows 600 requests a minute per key" \
  --arg body "The public API's rate limit is 600 requests a minute per key, with a burst of 50, per a reviewer on acme/api#88." >/dev/null
# Their meaning, worked out in the background, before any prompt asks.
for _ in $(seq 120); do
  [ "$(sqlite3 "$demo/state/wheelhouse.db" "select count(*) from memory_vec" 2>/dev/null || echo 0)" -ge 12 ] && break
  [ -d "$demo/state/models" ] || break
  sleep 0.5
done
prompt webhooks "Retry failed webhook deliveries with backoff. A 5xx or a timeout is retried up to 3 times; a 4xx isn't. Tests for both."
cat >"$demo/reply-webhooks.md" <<'EOF'
Here's the plan before I change anything:

1. **`deliver.ts`**: wrap the POST in a retry loop. 5xx and timeouts retry with backoff (1s, 2s, 4s); a 4xx fails at once, since resending can't fix it.
2. **Jitter**: up to 250 ms on each wait, so one outage doesn't make every retry land at the same moment.
3. **Tests**: one per case, with a fake clock so they run in milliseconds.

| Response | Retried | Logged |
| --- | :---: | --- |
| 5xx, timeout | up to 3 times | each attempt |
| 4xx | no | once, as failed |

Going ahead with that.
EOF
reply webhooks "$(cat "$demo/reply-webhooks.md")"
prompt webhooks "Also log each retry with its attempt number, so support can see them."
prompt checkout "The checkout tests fail after the cart refactor. Fix them."
prompt pricing "Bundle discounts: apply the larger of the bundle price and the item discounts, never both."
reply pricing "Done. **\`applyBundle\`** now takes the larger discount, never both, and the cart test covers a bundle that also has an item on sale. All 214 pricing tests pass. Not committed: say if you want a PR."
prompt docs "Update the API docs for webhook retries."
reply docs "Updated **docs/webhooks.md**: retries, which responses are final, and the new \`X-Attempt\` header. The OpenAPI file is regenerated."

W=$(docket webhooks)
C=$(docket checkout)
S=$(docket search)
M=$(docket migrations)
"$wh" set "$W" --title "Retry failed webhook deliveries" >/dev/null
"$wh" set "$C" --title "Fix the checkout tests after the cart refactor" >/dev/null
"$wh" set "$S" --title "Reindex products after the catalog import" >/dev/null
"$wh" set "$M" --title "Add a region column to orders" >/dev/null
"$wh" set "$(docket docs)" --status done >/dev/null
"$wh" intent "$W" - >/dev/null <<'EOF'
A flaky endpoint shouldn't lose events: failed deliveries retry with backoff, and the ones that can't succeed stop at once.

## Acceptance

- [x] A 5xx or a timeout is retried up to 3 times, with backoff and jitter
- [x] A 4xx isn't retried, and is logged once as failed
- [ ] Each retry is logged with its attempt number
- [ ] `pnpm test --filter webhooks` passes

> [!NOTE]
> Out of scope: a dead-letter queue. That's its own docket.
EOF
"$wh" intent "$C" - >/dev/null <<'EOF'
The checkout tests pass again after the cart refactor, without changing what checkout does.

## Acceptance

- [ ] `pnpm test --filter checkout` passes
- [ ] No change to checkout's behavior: only imports and fixtures
EOF
cat >"$demo/retry-design.md" <<'EOF'
# Webhook retries

Deliveries that fail with a 5xx or time out are retried three times, waiting 1s, 2s and 4s, each with up to 250 ms of jitter. A 4xx is final: the endpoint said no, and resending won't change its mind.

| Attempt | Wait | Total |
| --- | --- | --- |
| 1 | 1s | 1s |
| 2 | 2s | 3s |
| 3 | 4s | 7s |

After the third failure the delivery is marked failed, and the endpoint's failure count goes up. Five in an hour pauses the endpoint.
EOF
# A decision in force on the hero docket: the agent asked, you answered.
q=$(api -X POST "$base/api/messages" -d "$(jq -n '{to: "me", block: "block:webhooks", subject: "How many retries?",
  body: "Three keeps a down endpoint to four calls a minute; five rides out longer blips. Which cap?", options: ["3", "5"]}')" | jq -r .id)
api -X POST "$base/api/messages/$q/reply" -d '{"body": "To match the API docs.", "choice": "3"}' >/dev/null
"$wh" attach "$demo/retry-design.md" --docket "$W" --title "Retry design" >/dev/null
"$wh" attach https://claude.ai/artifact/demo-retry-timeline --docket "$W" --title "Retry timeline (Claude artifact)" >/dev/null
api -X POST "$base/api/messages" -d "$(jq -n '{to: "me", block: "block:search", subject: "Reindex now or tonight?",
  body: "The catalog import finished: 18,204 products. Reindexing takes about 20 minutes and slows search while it runs. I would run it tonight at 2am, when traffic is lowest; meanwhile new products only show up by exact name.",
  options: ["Tonight at 2am", "Now"]}')" >/dev/null
api -X POST "$base/api/import/rex-reviewer" -d '{"force": true}' >/dev/null
api -X POST "$base/api/review/settings" -d '{"enabled": true, "paused": true}' >/dev/null || true
api -X POST "$base/api/build/settings" -d '{"paused": true}' >/dev/null || true
# New agents open in Rex, the runtime the site recommends, whatever the hub
# would pick on its own.
"$wh" settings set runtime rex >/dev/null
# Verify: the hero docket's checks, run by the hub; a docket on hold.
"$wh" check "$W" --wait >/dev/null || true
"$wh" hold "$M" "Waiting on the DBA's review of the migration" >/dev/null

# Changes: the webhook docket's branch, one commit and an edit not yet
# committed, and a comment on the line the agent should change.
(
  cd "$demo/home/code/acme-api"
  git update-ref refs/remotes/origin/main main && git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main
  git checkout --quiet -b eng-142-retry-failed-webhooks
  cat >deliver.ts <<'TS'
export function deliver() {}

/** Retry a failed delivery: 5xx and timeouts only, with backoff. */
export async function retry(send: () => Promise<Response>) {
  const tries = 5;
  for (let i = 0; i < tries; i++) {
    const r = await send();
    if (r.ok || (r.status >= 400 && r.status < 500)) return r;
    await sleep(250 * 2 ** i);
  }
}
TS
  git commit --quiet -am "feat: retry failed deliveries"
  printf '\nconst sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));\n' >>deliver.ts
)
base_sha=$(git -C "$demo/home/code/acme-api" rev-parse main)
head_sha=$(git -C "$demo/home/code/acme-api" rev-parse HEAD)
api -X POST "$base/api/dockets/$W/comments" -d "$(jq -n --arg from "$base_sha" --arg head "$head_sha" \
  '{path: "deliver.ts", side: "additions", line: 5, from: $from, to: null, head: $head, excerpt: "  const tries = 5;", tell: false,
    body: "Cap it at **3**, as decided: five keeps a down endpoint busy for too long."}')" >/dev/null

# A call on the webhooks docket: its transcript in, and the Listener's
# proposals (a stand-in, so the shots stay the same); one applied, so both
# states show, and the intent change left open to show its diff.
K=$(api -X POST "$base/api/calls" -d "$(jq -n --arg w "$W" '{docket: $w, title: "Webhooks sync", transcript: "Dana: Where are we on the webhook retries?\nSam: Retries are 5xx and timeouts only, and three tries at most. That is settled.\nDana: Good. Anything that runs out of tries goes to the dead-letter queue. Put that in the spec.\nSam: Can the checkout agent tell us whether the cart test covers a bundle on sale?\nDana: I will ask. Somebody should write the runbook for the outage page before Friday.\nSam: Agreed, make it its own piece of work."}')" | jq -r .call)
for _ in $(seq 60); do
  [ "$(api "$base/api/dockets/$W" | jq -r '.calls[0].listening.state')" = done ] && break
  sleep 0.5
done
first=$(api "$base/api/dockets/$W" | jq -r --argjson k "$K" '.calls[] | select(.call == $k) | .proposals[0].n')
api -X POST "$base/api/dockets/$W/proposals/$first" -d '{"action": "apply"}' >/dev/null

# Recap's tokens and cost: a week of made-up usage, kept the way the hub's
# snapshots keep it (no transcripts in this world to read), one model unpriced.
python3 - "$demo/state/wheelhouse.db" "$(api "$base/api/state" | jq -r '[.dockets[].id] | join(",")')" <<'PY'
import random, sqlite3, sys, time
db, ids = sqlite3.connect(sys.argv[1]), sys.argv[2].split(",")
random.seed(7)
now = int(time.time()) // 60 * 60
plan = [("anthropic", "Opus 5.5", 9_000_000), ("anthropic", "Opus 5.5", 5_000_000), ("openai", "GPT-6.2 Sol", 4_000_000),
        ("openai", "GPT-6.2 Astra", 1_500_000), ("google", "Gemini 4 Neon", 600_000), ("anthropic", "Haiku 5.5", 200_000), ("ollama", "Llama 4", 300_000)]
for n, (provider, model, per_day) in enumerate(plan):
    docket = ids[n % len(ids)]
    for day in range(7):
        for k in range(6):
            minute = now - day * 86400 - k * 3600 - random.randint(0, 50) * 60
            t = int(per_day / 6 * random.uniform(0.5, 1.5))
            write = int(t * 0.06)
            db.execute("INSERT OR REPLACE INTO usage (file, minute, provider, model, docket, input, cache_read, cache_write, output, write_1h) VALUES (?,?,?,?,?,?,?,?,?,?)",
                       (f"demo:{n}", minute, provider, model, docket, int(t * 0.02), int(t * 0.9), write, int(t * 0.02), int(write * 0.95) if provider == "anthropic" else 0))
for k in ("usage.snapshot", "usage.snapshot_ran"):
    db.execute("INSERT OR REPLACE INTO meta (k, v) VALUES (?, ?)", (k, str(now)))
db.commit()
PY

# Herdr: the acme-web space, beside Rex's sessions, last, so its dockets
# come after the others (D-8, D-9).
# Its a11y agent's ask is older than Rex's checkout ask, so the Inbox leads
# with Rex, the runtime the site recommends.
ms() { echo $(( ($(date +%s) - $1 * 60) * 1000 )); }
herdr_term() { # address pane app status-json minutes-ago
  jq -nc --arg a "$1" --arg p "$2" --arg app "$3" --argjson st "$4" --argjson ms "$(ms "$5")" --arg c "$demo/home/code/acme-web" --rawfile screen "$here/screens/$2.txt" \
    '{address: $a, state: "live", cwd: $c, name: null, labels: {"herdr.space": "acme-web", "herdr.tab": ("acme-web." + $p), "wh.session": "acme-web", "wh.tab": $p, "wh.pane": $p},
      status: ($st + {app: $app}), status_ms: $ms, foreground: {name: (if $app == "codex" then "codex" else "claude" end), cwd: $c}, screen: $screen}'
}
jq -n --argjson a "$(herdr_term t1 landing codex '{"state": "working", "msg": "Rebuilding the hero with the new pricing"}' 1)" \
  --argjson b "$(herdr_term t2 a11y claude-code '{"state": "blocked", "kind": "permission", "msg": "Bash: npx playwright test a11y"}' 6)" \
  --arg dgx "$demo/dgx" '{terminals: [$a, $b], sent: [], keys: [], focused: [], restarts: 0, n: 2, machines: [{name: "dgx", home: $dgx}]}' >"$demo/hc.json.new" && mv "$demo/hc.json.new" "$demo/hc.json"
for _ in $(seq 60); do
  n=$(api "$base/api/state" | jq '[.agents[] | select(.runtime == "herdr" and .docket)] | length')
  [ "$n" -ge 2 ] && break
  sleep 0.5
done
[ "$n" -ge 2 ] || { echo "the demo hub didn't pick up Herdr's agents:" >&2; tail "$demo/hub.log" >&2; exit 1; }
for b in herdr:t1 herdr:t2; do hook "$b" SessionStart "$(jq -n --arg s "s-${b#herdr:}" '{session_id: $s, source: "startup"}')"; done
prompt herdr:t1 "The landing page's hero still shows last year's prices. Rebuild it from the pricing API, and keep the layout."
prompt herdr:t2 "Run the accessibility checks on the new checkout and fix what they find."
L=$(api "$base/api/state" | jq -r '.agents[] | select(.block == "herdr:t1") | .docket')
"$wh" set "$L" --title "Rebuild the landing hero from the pricing API" >/dev/null
"$wh" set "$(api "$base/api/state" | jq -r '.agents[] | select(.block == "herdr:t2") | .docket')" --title "Fix the checkout's a11y findings" >/dev/null
# An agent in Herdr asks one in Rex: they talk across runtimes.
api -X POST "$base/api/messages" -d "$(jq -n '{to: "acme-api/webhooks", block: "herdr:t1", body: "Does the pricing API retry on a 5xx now? The hero reads it on every deploy."}')" >/dev/null
sleep 2

# Traffic: agents coordinating, for the Traffic view. Pricing and search
# are between turns, so what's sent them goes in; webhooks and the a11y
# agent are working, and checkout waits on a permission, so theirs wait.
say() { api -X POST "$base/api/messages" -d "$(jq -n --arg to "$1" --arg b "$2" --arg body "$3" '{to: $to, block: $b, body: $body}')" | jq -r .id; }
answer() { api -X POST "$base/api/messages/$1/reply" -d "$(jq -n --arg b "$2" --arg body "$3" '{block: $b, body: $body}')" >/dev/null; }
s1=$(say storefront/pricing block:webhooks "The price webhook's payload is integer cents now. Does the storefront parse it with Cents.parse, or still parseFloat?")
sleep 3
answer "$s1" block:pricing "Cents.parse everywhere since this morning; parseFloat is gone from the storefront."
s2=$(say storefront/pricing block:search "Reindex finished: 18,204 products. Prices in the index are cents; the facets round to dollars for display only.")
sleep 3
answer "$s2" block:pricing "Thanks. The landing hero reads the same index, so I'll tell the landing agent."
say acme-api/checkout herdr:t2 "The checkout's focus order skips the coupon field on Safari. Is that markup yours, or the payment iframe's?" >/dev/null
say acme-api/webhooks block:pricing "Prices are cents in the index too now; the landing hero can read them without converting." >/dev/null
sleep 2

# Images for the landing agent (Herdr's): the hero as it should look, marked
# up with a box and numbered pins, sent with an instruction; then its
# screenshot of what it built, attached against that. Rendered from
# scripts/screens/hero.html, as a page of the made-up world.
stage_hero_images() {
  stage() { curl -fsS -H 'x-wheelhouse: 1' --data-binary @"$demo/$1.png" "$base/api/images?name=$2" | jq -r .digest; }
  hero=$(stage hero hero.png)
  marked=$(stage marked hero.png)
  api -X POST "$base/api/dockets/$L/compose" -d "$(jq -n --arg m "$marked" --arg o "$hero" '{text: "@landing build the hero like this: the copy and the plans are final.", images: [{digest: $m, name: "hero.png", original: $o,
    caption: "The new pricing hero: three plans, Team picked",
    pins: [{n: 1, note: "Yearly and monthly as a toggle, yearly first"}, {n: 2, note: "One filled button, on Team only; the others outlined"}]}]}')" >/dev/null
  ref=$(api "$base/api/dockets/$L/images" | jq -r '[.images[] | select(.image == "reference")][0].seq')
  api -X POST "$base/api/dockets/$L/artifacts" -d "$(jq -n --rawfile b <(base64 <"$demo/built.png") --argjson ref "$ref" \
    '{name: "hero-built.png", title: "The hero as built", content: ($b | gsub("\\s"; "")), against: $ref, block: "herdr:t1"}')" >/dev/null
}

render_hero_images() {
  cat >"$demo/hero-manifest.json" <<EOF
[
  {"url": "file://$here/screens/hero.html?hero", "out": "$demo/hero.png", "scheme": "light", "size": "hero"},
  {"url": "file://$here/screens/hero.html?marked", "out": "$demo/marked.png", "scheme": "light", "size": "hero"},
  {"url": "file://$here/screens/hero.html?built", "out": "$demo/built.png", "scheme": "light", "size": "hero"}
]
EOF
  shot_py --batch "$demo/hero-manifest.json" >/dev/null
}

if [ -n "$serve" ]; then
  if command -v uv >/dev/null 2>&1 && render_hero_images 2>/dev/null; then
    stage_hero_images
  else
    echo "note: skipped demo hero images (Playwright WebKit not available)" >&2
  fi
  mkdir -p "$(dirname "$served")"
  rm -f "$served"
  printf 'demo=%s\n' "$demo" >"$served"
  echo "The made-up world's hub: $base (Ctrl-C stops it)"
  echo "Shoot from it again: SHOTS='glob,...' or MAC_SHOTS=name,... scripts/screenshots.sh --again"
  wait "$hub"
  exit 0
fi

render_hero_images
stage_hero_images
take_shots
