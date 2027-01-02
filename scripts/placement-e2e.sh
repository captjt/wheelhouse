#!/usr/bin/env bash
# Fleet v2 placement end to end:
# three workers (studio embedded, mbp remote, mini remote) across scratch
# hubs on stand-ins (fake-rex and local scratch Git clones), covering J1
# step 5's four cases (pools, pin, auto, impossible requirement) plus
# `wh run why` and the change feed from the CLI (`wh run start --wait`,
# `wh run follow`, and `/api/v1/snapshot` -> `/api/v1/changes`).
#
#   scripts/placement-e2e.sh         # exits non-zero on the first failure
#   KEEP=1 scripts/placement-e2e.sh  # keep the scratch directory to look at
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(cd "$(mktemp -d)" && pwd -P)
port=${PORT:-7800}
port_b=$((port + 1))
port_c=$((port + 2))
port_yard=$((port + 3))
a_url="http://127.0.0.1:$port"
b_url="http://127.0.0.1:$port_b"
c_url="http://127.0.0.1:$port_c"
yard_url="http://127.0.0.1:$port_yard"
pid_a=""
pid_b=""
pid_c=""
pid_yard=""

stop() { # pid variable name
  local p=${!1}
  if [ -n "$p" ]; then
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  fi
  eval "$1=''"
}
cleanup() {
  stop pid_yard
  stop pid_a
  stop pid_b
  stop pid_c
  for s in "${sock_a:-}" "${sock_b:-}" "${sock_c:-}"; do
    [ -z "$s" ] || pkill -f -- "--socket $s" 2>/dev/null || true
  done
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t" 2>/dev/null || { sleep 1; rm -rf "$t"; }; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  printf '\nHub A workers:\n' >&2
  on a "$wh" workers ls --json >&2 || true
  for h in a b c; do
    printf '\nHub %s log:\n' "$h" >&2
    tail -30 "$t/$h.log" >&2 || true
  done
  exit 1
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml"
wh="$root/target/release/wh"

# --- Scratch origin repo and three local clones (one per worker) ----------------
origin="$t/origin/acme/api.git"
git init --bare --quiet -b main "$origin"
mkdir -p "$t/home" "$t/a" "$t/b" "$t/c"
git clone --quiet "$origin" "$t/a/checkout" 2>/dev/null
(
  cd "$t/a/checkout"
  git config user.email you@example.com
  git config user.name You
  printf 'export function ping() { return "ok"; }\n' >ping.ts
  git add . && git commit --quiet -m "chore: seed repo"
  git push --quiet origin HEAD:main
)
SHA=$(git -C "$t/a/checkout" rev-parse HEAD)
git clone --quiet "$origin" "$t/b/checkout" 2>/dev/null
git clone --quiet "$origin" "$t/c/checkout" 2>/dev/null

# Each worker's stand-in Rex world (distinct host_id) and Review config naming its clone.
for h in a b c; do
  jq -n --arg home "$t/home" --arg id "host-$h" \
    '{home: $home, host_id: $id, instance_id: "rex-boot-1", sessions: [], pasted: [], keys: [], focused: []}' >"$t/rex-$h.json"
  cat >"$t/$h/review.lua" <<EOF
return {
  repos = { ["acme/api"] = { checkout = "$t/$h/checkout" } },
}
EOF
done

sock_a=$(mktemp -u /tmp/wh-pa.XXXX).sock
sock_b=$(mktemp -u /tmp/wh-pb.XXXX).sock
sock_c=$(mktemp -u /tmp/wh-pc.XXXX).sock
export HOME="$t/home" USER=you WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_REX="$here/fake-rex" \
  WH_BUILD_CONFIG="$t/none.lua"
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT REX_SERVER HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS
jq -n '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0, machines: []}' >"$t/hc.json"

echo '{"fleet": {"node": "studio", "prefix": "S"}, "execution": {"slots": 2}}' >"$t/a/settings.json"
echo '{"execution": {"slots": 2}}' >"$t/b/settings.json"
echo '{"execution": {"slots": 2}}' >"$t/c/settings.json"

on() { # a|b|c command...
  local h=$1 p s
  shift
  case $h in
    a) p=$port; s=$sock_a ;;
    b) p=$port_b; s=$sock_b ;;
    c) p=$port_c; s=$sock_c ;;
  esac
  WH_STATE="$t/$h/state" WH_SOCKET="$s" WH_HTTP="127.0.0.1:$p" WH_SETTINGS="$t/$h/settings.json" \
    WH_WORLD="$t/rex-$h.json" WH_REVIEW_CONFIG="$t/$h/review.lua" WH_BUILD_DATA="$t/$h/build" WH_REVIEW_DATA="$t/$h/review" "$@"
}

start() { # a|b|c
  local h=$1 url
  on "$h" exec "$wh" serve >>"$t/$h.log" 2>&1 &
  eval "pid_$h=$!"
  case $h in
    a) url=$a_url ;;
    b) url=$b_url ;;
    c) url=$c_url ;;
  esac
  for _ in $(seq 80); do curl -fsS -H 'x-wheelhouse: 1' "$url/api/state" >/dev/null 2>&1 && return 0; sleep 0.25; done
  fail "hub $h didn't start"
}

api() { # path curl-args... (against control plane A)
  local path=$1
  shift
  curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$a_url$path" "$@"
}

until_() { # what seconds command...
  local what=$1 secs=$2
  shift 2
  for _ in $(seq $((secs * 4))); do
    "$@" >/dev/null 2>&1 && return 0
    sleep 0.25
  done
  fail "$what"
}

run_is() { [ "$(on a "$wh" run show "$1" --json | jq -r .status)" = "$2" ]; }
worker_of() { on a "$wh" run show "$1" --json | jq -r '.attempts[-1].worker_label'; }
panes_of() { jq '[.sessions[]?.windows[]?.blocks[]?] | length' "$t/rex-$1.json"; }
worker_ready() { on a "$wh" workers show "$1" --json | jq -e '.observation.quality == "current" and .state == "active" and (.capabilities.workspace.repos | index("acme/api") != null)'; }

start a
start b
start c

step "enroll two remote workers (mbp, mini) beside the embedded worker (studio)"
until_ "embedded worker studio ready with acme/api" 20 worker_ready studio
on a "$wh" workers grant studio --projects '*' --json >/dev/null || fail "grant studio projects"
for pair in "b:mbp" "c:mini"; do
  h=${pair%%:*}
  name=${pair##*:}
  inv=$(on a "$wh" workers invite "$name" --projects '*' --slots 2 --json) || fail "invite $name: $inv"
  code=$(jq -r .code <<<"$inv")
  printf '%s\n' "$code" | on "$h" "$wh" worker enroll --server "$a_url" --code - --name "$name" >/dev/null || fail "enroll $name"
  until_ "worker $name registered and advertising acme/api" 25 worker_ready "$name"
done
wlist=$(on a "$wh" workers ls --json)
jq -e '[.workers[] | select(.state == "active" and .observation.quality == "current")] | length == 3' <<<"$wlist" >/dev/null || fail "expected 3 active workers: $wlist"
ok "3 active workers linked (studio embedded, mbp remote, mini remote), all advertising acme/api"

# --- Case 1: Pools (J1 step 5) --------------------------------------------------
step "pool placement: mac-gpu with mini only, plus preview and wh run why"
on a "$wh" pools set mac-gpu --description "GPU hosts" --json >/dev/null || fail "pools set"
on a "$wh" workers grant mini --pools mac-gpu --labels gpu --json >/dev/null || fail "workers grant mini"
until_ "pool mac-gpu lists mini" 15 bash -c "WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' pools show mac-gpu --json | jq -e '.members | any(.label == \"mini\")'"

prev=$(on a "$wh" run start --repo acme/api --head "$SHA" --pool mac-gpu --preview --json "Preview pool run") || fail "preview: $prev"
jq -e '.candidates | any(.label == "mini" and .eligible == true and .chosen == true)' <<<"$prev" >/dev/null || fail "unexpected preview: $prev"
jq -e '.candidates | map(select(.label != "mini")) | all(.eligible == false and (.reasons | index("not_in_pool") != null))' <<<"$prev" >/dev/null || fail "preview non-pool reasons: $prev"

r_pool=$(on a "$wh" run start --repo acme/api --head "$SHA" --pool mac-gpu --json "Pool task") || fail "pool start: $r_pool"
RUN_POOL=$(jq -r .run.run <<<"$r_pool")
until_ "pool run reaches running" 30 run_is "$RUN_POOL" running
[ "$(worker_of "$RUN_POOL")" = mini ] || fail "pool run placed on $(worker_of "$RUN_POOL"), expected mini"
[ "$(panes_of c)" = 1 ] && [ "$(panes_of a)" = 0 ] && [ "$(panes_of b)" = 0 ] || fail "pane counts: a=$(panes_of a) b=$(panes_of b) c=$(panes_of c)"

why_pool_json=$(on a "$wh" run why "$RUN_POOL" --json) || fail "wh run why pool json"
jq -e '.stage == "placed" and (.text | contains("mini"))' <<<"$why_pool_json" >/dev/null || fail "why pool json: $why_pool_json"
why_pool_text=$(on a "$wh" run why "$RUN_POOL") || fail "wh run why pool text"
grep -q "mini" <<<"$why_pool_text" || fail "wh run why text missing mini: $why_pool_text"

on a "$wh" run cancel "$RUN_POOL" --json </dev/null >/dev/null || fail "cancel pool run"
until_ "pool run ends" 30 run_is "$RUN_POOL" ended
ok "pool run placed on mini in isolated worktree, preview and wh run why verified"

# --- Case 2: Pin (J1 step 5) ----------------------------------------------------
step "pin placement: --on mbp"
r_pin=$(on a "$wh" run start --on mbp --repo acme/api --head "$SHA" --json "Pinned task") || fail "pin start: $r_pin"
RUN_PIN=$(jq -r .run.run <<<"$r_pin")
until_ "pinned run reaches running" 30 run_is "$RUN_PIN" running
[ "$(worker_of "$RUN_PIN")" = mbp ] || fail "pinned run placed on $(worker_of "$RUN_PIN"), expected mbp"
[ "$(panes_of b)" = 1 ] && [ "$(panes_of a)" = 0 ] && [ "$(panes_of c)" = 0 ] || fail "pane counts after pin: a=$(panes_of a) b=$(panes_of b) c=$(panes_of c)"
why_pin=$(on a "$wh" run why "$RUN_PIN" --json) || fail "wh run why pin"
jq -e '.stage == "placed" and (.text | contains("mbp"))' <<<"$why_pin" >/dev/null || fail "why pin json: $why_pin"
on a "$wh" run cancel "$RUN_PIN" --json </dev/null >/dev/null || fail "cancel pin run"
until_ "pinned run ends" 30 run_is "$RUN_PIN" ended
ok "pinned run placed on mbp and wh run why verified"

# --- Case 3: auto (J1 step 5) ---------------------------------------------------
step "auto placement: four concurrent runs fill origin (studio) then spread across mbp and mini"
r_a1=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --json "Auto task 1") || fail "auto 1"
r_a2=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --json "Auto task 2") || fail "auto 2"
r_a3=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --json "Auto task 3") || fail "auto 3"
r_a4=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --json "Auto task 4") || fail "auto 4"
A1=$(jq -r .run.run <<<"$r_a1")
A2=$(jq -r .run.run <<<"$r_a2")
A3=$(jq -r .run.run <<<"$r_a3")
A4=$(jq -r .run.run <<<"$r_a4")
for r in "$A1" "$A2" "$A3" "$A4"; do
  until_ "auto run $r reaches running" 30 run_is "$r" running
done
w1=$(worker_of "$A1")
w2=$(worker_of "$A2")
w3=$(worker_of "$A3")
w4=$(worker_of "$A4")
[ "$w1" = studio ] && [ "$w2" = studio ] || fail "expected auto to fill origin (studio) first, got: $w1, $w2, $w3, $w4"
distinct=$(printf '%s\n%s\n%s\n%s\n' "$w1" "$w2" "$w3" "$w4" | sort -u | wc -l | tr -d ' ')
[ "$distinct" = 3 ] || fail "expected 4 auto runs to spill across all 3 workers, got: $w1, $w2, $w3, $w4"
why_auto=$(on a "$wh" run why "$A3" --json) || fail "wh run why auto"
jq -e --arg w "$w3" '.stage == "placed" and (.text | contains($w))' <<<"$why_auto" >/dev/null || fail "why auto json: $why_auto"
for r in "$A1" "$A2" "$A3" "$A4"; do
  on a "$wh" run cancel "$r" --json </dev/null >/dev/null || fail "cancel $r"
done
for r in "$A1" "$A2" "$A3" "$A4"; do
  until_ "auto run $r ends" 30 run_is "$r" ended
done
ok "4 auto runs reached all 3 workers ($w1, $w2, $w3, $w4)"

# --- Case 4: Impossible requirement (J1 step 5) ---------------------------------
step "impossible requirement: stays queued with wh run why naming eligibility"
r_imp=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires cuda-99 --json "Impossible task") || fail "impossible start: $r_imp"
RUN_IMP=$(jq -r .run.run <<<"$r_imp")
sleep 2
run_is "$RUN_IMP" queued || fail "impossible run left queued: $(on a "$wh" run show "$RUN_IMP" --json)"
[ "$(panes_of a)" = 0 ] && [ "$(panes_of b)" = 0 ] && [ "$(panes_of c)" = 0 ] || fail "impossible run created a pane"

why_imp_json=$(on a "$wh" run why "$RUN_IMP" --json) || fail "wh run why impossible json"
jq -e '.stage == "eligibility" and .code == "missing_tool" and (.text | contains("cuda-99")) and (.candidates | length == 3) and (.candidates | all(.eligible == false))' <<<"$why_imp_json" >/dev/null ||
  fail "why impossible json: $why_imp_json"
why_imp_text=$(on a "$wh" run why "$RUN_IMP") || fail "wh run why impossible text"
grep -q "no worker has cuda-99" <<<"$why_imp_text" || fail "why impossible text missing 'no worker has cuda-99': $why_imp_text"
on a "$wh" run cancel "$RUN_IMP" --json </dev/null >/dev/null || fail "cancel impossible run"
until_ "impossible run ends" 20 run_is "$RUN_IMP" ended
ok "impossible requirement stayed queued with stage=eligibility across all 3 workers"

# --- Change feed from CLI: --wait, wh run follow, and snapshot -> changes -------
step "change feed from CLI: wh run start --wait, wh run follow, and snapshot -> changes"
snap=$(api "/api/v1/snapshot") || fail "snapshot"
cursor=$(jq -r .cursor <<<"$snap")
[ -n "$cursor" ] && [ "$cursor" != null ] || fail "snapshot cursor: $snap"

wait_out=$(on a "$wh" run start --on mbp --repo acme/api --head "$SHA" --wait "Wait feed task") || fail "run start --wait: $wait_out"
WAIT_ALIAS=$(grep -oE 'S-[0-9]+/r[0-9]+' <<<"$wait_out" | head -1)
[ -n "$WAIT_ALIAS" ] || fail "wait output missing alias: $wait_out"
RUN_FEED=$(on a "$wh" run show "$WAIT_ALIAS" --json | jq -r .run)
run_is "$RUN_FEED" running || fail "--wait returned before running"
ls_running=$(on a "$wh" run ls --json) || fail "wh run ls --json (running)"
jq -e --arg r "$RUN_FEED" '.runs | any(.run == $r and .status == "running")' <<<"$ls_running" >/dev/null || fail "wh run ls --json missed running $RUN_FEED: $ls_running"

follow_log="$t/follow.jsonl"
on a "$wh" run follow "$RUN_FEED" --json >"$follow_log" 2>&1 &
follow_pid=$!
sleep 1
on a "$wh" run cancel "$RUN_FEED" --json </dev/null >/dev/null || fail "cancel feed run"
until_ "feed run ends" 30 run_is "$RUN_FEED" ended
follow_rc=0
wait "$follow_pid" || follow_rc=$?
[ "$follow_rc" = 4 ] || fail "wh run follow expected exit 4 (canceled), got $follow_rc: $(cat "$follow_log")"
jq -s -e 'any(.status == "running") and any(.status == "ended" and .outcome == "canceled")' "$follow_log" >/dev/null || fail "wh run follow missed lifecycle transitions: $(cat "$follow_log")"
ls_ended=$(on a "$wh" run ls --all --json) || fail "wh run ls --all --json"
jq -e --arg r "$RUN_FEED" '.runs | any(.run == $r and .status == "ended" and .outcome == "canceled")' <<<"$ls_ended" >/dev/null || fail "wh run ls --all --json missed ended $RUN_FEED: $ls_ended"

chg=$(api "/api/v1/changes?cursor=$cursor") || fail "changes after cursor $cursor"
jq -e --arg r "$RUN_FEED" '.changes | any(.subject.kind == "run" and .subject.run == $r)' <<<"$chg" >/dev/null || fail "changes missed $RUN_FEED: $chg"
ok "wh run start --wait, wh run ls --json, wh run follow, and /api/v1/snapshot -> /api/v1/changes verified"

# --- Case 5: Opt-in execution.auto_pools beside Mac workers (S-180 PR 3) -------
step "opt-in execution.auto_pools: default-off safety, Linux Yard pool routing, and os:macos/xcode exclusion"
mkdir -p "$t/yard"
inv_y=$(on a "$wh" workers invite yard --provider --pool yard:rex-claude --projects 'acme/*' --roles agent --json) || fail "invite yard: $inv_y"
code_y=$(jq -r .code <<<"$inv_y")
printf '%s\n' "$code_y" >"$t/yard/code"
chmod 600 "$t/yard/code"
python3 "$here/fake-yard" \
  --server "$a_url" \
  --code-file "$t/yard/code" \
  --label yard \
  --template rex-claude \
  --max 2 \
  --state-dir "$t/yard/state" \
  --control-port "$port_yard" \
  --queue-s 0 \
  >>"$t/yard.log" 2>&1 &
pid_yard=$!
until_ "fake-yard control port up" 15 curl -fsS "$yard_url/status"
until_ "provider yard registered on hub A" 15 bash -c "
  WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' \
    '$wh' providers show yard --json | jq -e '.state == \"active\" and .observation.quality == \"current\" and (.pools | any(.name == \"yard:rex-claude\"))'
"

# Default-off: execution.auto_pools unset -> --auto --requires os:linux stays queued across the 3 Mac workers.
r_lin_off=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires os:linux --json "Linux run before opt-in") || fail "start lin off: $r_lin_off"
RUN_LIN_OFF=$(jq -r .run.run <<<"$r_lin_off")
sleep 2
run_is "$RUN_LIN_OFF" queued || fail "default-off --auto --requires os:linux left queued: $(on a "$wh" run show "$RUN_LIN_OFF" --json)"
why_lin_off=$(on a "$wh" run why "$RUN_LIN_OFF" --json) || fail "why lin off"
jq -e '.stage == "eligibility" and (.candidates | length == 3) and (.candidates | all(.eligible == false))' <<<"$why_lin_off" >/dev/null || fail "unexpected why lin off: $why_lin_off"
on a "$wh" run cancel "$RUN_LIN_OFF" --json </dev/null >/dev/null || fail "cancel lin off"
until_ "lin off run ends" 20 run_is "$RUN_LIN_OFF" ended

# Enable execution.auto_pools = ["yard:rex-claude"] -> macOS/Xcode runs still exclude Linux Yard pool, while os:linux routes onto yard:rex-claude.
echo '{"fleet": {"node": "studio", "prefix": "S"}, "execution": {"slots": 2, "auto_pools": ["yard:rex-claude"]}}' >"$t/a/settings.json"
prev_mac=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires os:macos --preview --json "macOS preview") || fail "preview macos: $prev_mac"
jq -e '.candidates | any(.kind == "pool" and .label == "yard:rex-claude" and .eligible == false and (.reasons | index("os_mismatch") != null))' <<<"$prev_mac" >/dev/null || fail "macos preview missed Linux pool exclusion: $prev_mac"
jq -e '.candidates | any(.kind == "worker" and .chosen == true)' <<<"$prev_mac" >/dev/null || fail "macos preview should choose a Mac worker: $prev_mac"

prev_xcode=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires xcode-check --preview --json "Xcode preview") || fail "preview xcode: $prev_xcode"
jq -e '.candidates | any(.kind == "pool" and .label == "yard:rex-claude" and .eligible == false and (.reasons | index("missing_tool") != null))' <<<"$prev_xcode" >/dev/null || fail "xcode preview missed Linux pool exclusion: $prev_xcode"

r_lin_on=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires os:linux --json "Linux run after opt-in") || fail "start lin on: $r_lin_on"
RUN_LIN_ON=$(jq -r .run.run <<<"$r_lin_on")
until_ "opted-in Linux --auto run reaches running on yard:rex-claude" 25 run_is "$RUN_LIN_ON" running
LIN_POOL=$(sqlite3 "$t/a/state/wheelhouse.db" "SELECT pool FROM exec_attempts WHERE run_id = '$RUN_LIN_ON' AND n = 1")
[ "$LIN_POOL" = "yard:rex-claude" ] || fail "expected exec_attempts.pool='yard:rex-claude', got '$LIN_POOL'"
on a "$wh" run cancel "$RUN_LIN_ON" --json </dev/null >/dev/null || fail "cancel lin on"
until_ "opted-in Linux run ends" 20 run_is "$RUN_LIN_ON" ended
on a "$wh" providers revoke yard --reason "placement e2e cleanup" --json >/dev/null || fail "revoke yard"
ok "opt-in execution.auto_pools verified beside Mac workers: default-off safe, os:macos/xcode excluded, os:linux placed on yard:rex-claude"

printf '\nplacement e2e: PASS\n'
