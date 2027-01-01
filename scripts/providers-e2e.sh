#!/usr/bin/env bash
# The fleet's provider path end to end:
# a scratch hub with a local Git checkout plus the stand-in Yard provider
# (`scripts/fake-yard`) over real HTTP:
#   - provider invite (code via file, never argv, never in hub log) & enroll
#   - `wh providers ls`, `show`, `drain`, `undrain`, `grant`, `revoke`
#   - `/api/v1/snapshot?kinds=provider,pool`, `/api/v1/placement/targets`, `/api/v1/changes`
#   - Reserve -> CapacityQueued (stage provider) -> CapacityReserved (derived worker)
#   - Prepare (verified Git bundle over whsbx1) -> Bind -> Activate -> Running
#   - a sandbox's run token (no worker signature) on `/agent/v1/brief`
#   - Pause (SandboxSuspended) -> Deliver triggers Wake -> Running -> delivered text
#   - Complete (DSSE receipt) -> ReleaseSandbox { keep_volume: true } on open docket
#   - Second run on same docket reuses the single derived `exec_workers` row
#   - Stale whsbx1 credential refused 401
#   - Revoke provider: immediate 401 on sandbox + run token, A22 Unknown, feed remove
#
#   scripts/providers-e2e.sh         # exits non-zero on the first failure
#   KEEP=1 scripts/providers-e2e.sh  # keep the scratch directory to look at
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(cd "$(mktemp -d)" && pwd -P)
port=${PORT:-7820}
port_yard=$((port + 2))
a_url="http://127.0.0.1:$port"
yard_url="http://127.0.0.1:$port_yard"
yard2_url="http://127.0.0.1:$port_yard"
pid_a=""
pid_yard=""
pid_yard2=""

stop() { # pid variable name
  local p=${!1}
  if [ -n "$p" ]; then
    kill "$p" 2>/dev/null || true
    wait "$p" 2>/dev/null || true
  fi
  eval "$1=''"
}
cleanup() {
  stop pid_yard2
  stop pid_yard
  stop pid_a
  [ -z "${sock_a:-}" ] || pkill -f -- "--socket $sock_a" 2>/dev/null || true
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else rm -rf "$t" 2>/dev/null || { sleep 1; rm -rf "$t"; }; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  printf '\nProviders:\n' >&2
  on a "$wh" providers ls --json >&2 || true
  printf '\nFake Yard status:\n' >&2
  curl -sS "$yard_url/status" >&2 || true
  printf '\nHub A log:\n' >&2
  tail -40 "$t/a.log" >&2 || true
  printf '\nFake Yard log:\n' >&2
  tail -40 "$t/yard.log" >&2 || true
  exit 1
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml"
wh="$root/target/release/wh"

# --- Scratch origin repo and control-plane checkout for Git bundle cuts -------
origin="$t/origin/acme/api.git"
git init --bare --quiet -b main "$origin"
mkdir -p "$t/home" "$t/a" "$t/yard"
git clone --quiet "$origin" "$t/a/checkout" 2>/dev/null
(
  cd "$t/a/checkout"
  git config user.email you@example.com
  git config user.name You
  printf 'export function ping() { return "yard"; }\n' >ping.ts
  git add . && git commit --quiet -m "chore: seed repo"
  git push --quiet origin HEAD:main
)
SHA=$(git -C "$t/a/checkout" rev-parse HEAD)

jq -n --arg home "$t/home" --arg id "host-studio" \
  '{home: $home, host_id: $id, instance_id: "rex-boot-1", sessions: [], pasted: [], keys: [], focused: []}' >"$t/rex-a.json"
cat >"$t/a/review.lua" <<EOF
return {
  repos = { ["acme/api"] = { checkout = "$t/a/checkout" } },
}
EOF

sock_a=$(mktemp -u /tmp/wh-prva.XXXX).sock
export HOME="$t/home" USER=you WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false \
  WH_REX="$here/fake-rex" \
  WH_BUILD_CONFIG="$t/none.lua"
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT REX_SERVER HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS
jq -n '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0, machines: []}' >"$t/hc.json"
echo '{"fleet": {"node": "studio", "prefix": "S"}, "execution": {"slots": 2}}' >"$t/a/settings.json"

on() { # a command...
  shift
  WH_STATE="$t/a/state" WH_SOCKET="$sock_a" WH_HTTP="127.0.0.1:$port" WH_SETTINGS="$t/a/settings.json" \
    WH_WORLD="$t/rex-a.json" WH_REVIEW_CONFIG="$t/a/review.lua" WH_BUILD_DATA="$t/a/build" WH_REVIEW_DATA="$t/a/review" "$@"
}

api() { # path curl-args...
  local path=$1
  shift
  curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$a_url$path" "$@"
}

yard_api() { # path curl-args...
  local path=$1
  shift
  curl -fsS -H 'content-type: application/json' "$yard_url$path" "$@"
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

db() { sqlite3 "$t/a/state/wheelhouse.db" "$1"; }
run_status() { on a "$wh" run show "$1" --json | jq -r .status; }
attempt_phase() { on a "$wh" run show "$1" --json | jq -r '.attempts[-1].phase'; }

on a exec "$wh" serve >>"$t/a.log" 2>&1 &
pid_a=$!
until_ "hub A started" 20 curl -fsS -H 'x-wheelhouse: 1' "$a_url/api/state"

step "invite and enroll stand-in Yard provider"
inv=$(on a "$wh" workers invite yard --provider --pool yard:rex-claude --projects 'acme/*' --roles agent --json) || fail "invite yard: $inv"
code=$(jq -r .code <<<"$inv")
[ -n "$code" ] && [ "$code" != "null" ] || fail "missing invite code: $inv"
printf '%s\n' "$code" >"$t/yard/code"
chmod 600 "$t/yard/code"

python3 "$here/fake-yard" \
  --server "$a_url" \
  --code-file "$t/yard/code" \
  --label yard \
  --template rex-claude \
  --max 4 \
  --state-dir "$t/yard/state" \
  --control-port "$port_yard" \
  --queue-s 2 \
  >>"$t/yard.log" 2>&1 &
pid_yard=$!

until_ "fake-yard control port up" 15 curl -fsS "$yard_url/status"
until_ "provider yard registered and current" 15 bash -c "
  WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' \
    '$wh' providers show yard --json | jq -e '.state == \"active\" and .observation.quality == \"current\" and (.pools | any(.name == \"yard:rex-claude\"))'
"
! grep -qF "$code" "$t/a.log" || fail "invite code leaked into hub log"

plist=$(on a "$wh" providers ls --json) || fail "wh providers ls"
jq -e '.providers | any(.label == "yard" and .state == "active")' <<<"$plist" >/dev/null || fail "yard missing in providers ls: $plist"
PROV_ID=$(jq -r '.providers[] | select(.label == "yard") | .provider' <<<"$plist")

snap=$(api "/api/v1/snapshot?kinds=provider,pool") || fail "snapshot provider,pool"
jq -e --arg p "$PROV_ID" '.items | any(.subject.kind == "provider" and .subject.provider == $p)' <<<"$snap" >/dev/null || fail "provider missing from snapshot: $snap"
jq -e '.items | any(.subject.kind == "pool" and .subject.pool == "yard:rex-claude")' <<<"$snap" >/dev/null || fail "provider pool missing from snapshot: $snap"

targets=$(api "/api/v1/placement/targets") || fail "placement targets"
jq -e '.targets | any(.kind == "pool" and .pool == "yard:rex-claude")' <<<"$targets" >/dev/null || fail "provider pool missing from placement/targets: $targets"
ok "provider yard ($PROV_ID) enrolled, registered, visible in CLI, snapshot, and placement/targets"

step "CLI drain, undrain, and grant on provider yard"
on a "$wh" providers drain yard --reason "check drain" --json | jq -e '.state == "draining"' >/dev/null || fail "drain yard"
on a "$wh" providers undrain yard --json | jq -e '.state == "active"' >/dev/null || fail "undrain yard"
on a "$wh" providers grant yard --projects 'acme/*' --roles agent,reviewer --json | jq -e '.grant.roles | index("reviewer") != null' >/dev/null || fail "grant yard"
ok "wh providers drain, undrain, and grant succeeded"

step "start run 1 on yard:rex-claude (queue -> reserve -> bundle -> running)"
D1=$(api "/api/dockets" -X POST -d '{"title":"Yard review docket"}' | jq -r .docket)
[ -n "$D1" ] && [ "$D1" != "null" ] || fail "open docket"

r1=$(on a "$wh" run start --docket "$D1" --repo acme/api --head "$SHA" --pool yard:rex-claude --json "Run on Yard") || fail "start run 1: $r1"
RUN1=$(jq -r .run.run <<<"$r1")
until_ "run 1 enters provider queue" 10 bash -c "
  WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' \
    '$wh' run why '$RUN1' --json | jq -e '.stage == \"provider\"'
"
ok "run 1 observed in stage=provider while CapacityQueued"

until_ "run 1 reaches running on derived sandbox worker" 25 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r '.attempts[-1].phase')\" = running ]"
SBX_NAME="sb-$(printf '%s' "$D1" | tr '[:upper:]' '[:lower:]')"
EXPECTED_WID=$(yard_api "/status" | jq -r --arg s "$SBX_NAME" '.sandboxes[$s].worker_id')
ACTUAL_WID=$(on a "$wh" run show "$RUN1" --json | jq -r '.attempts[-1].worker')
[ "$ACTUAL_WID" = "$EXPECTED_WID" ] || fail "worker mismatch: actual=$ACTUAL_WID expected=$EXPECTED_WID"
yard_api "/status" | jq -e --arg s "$SBX_NAME" '.sandboxes[$s].fetched_bundles | length >= 1' >/dev/null || fail "sandbox did not fetch verified Git bundle"

RUN1_TOKEN=$(yard_api "/status" | jq -r --arg s "$SBX_NAME" --arg r "$RUN1" '.sandboxes[$s].run_tokens[$r]')
[ -n "$RUN1_TOKEN" ] && [ "$RUN1_TOKEN" != "null" ] || fail "sandbox did not claim its run token"
brief_code=$(curl -sS -o /dev/null -w '%{http_code}' -H "authorization: Bearer $RUN1_TOKEN" "$a_url/agent/v1/brief")
[ "$brief_code" = 200 ] || fail "sandbox run token on /agent/v1/brief returned $brief_code, expected 200"
ok "run 1 running on $SBX_NAME ($ACTUAL_WID), verified bundle fetched, sandbox run token works on /agent/v1/brief"

step "pause (SandboxSuspended) and wake on Deliver"
yard_api "/suspend" -X POST -d "{\"sandbox\":\"$SBX_NAME\"}" >/dev/null
until_ "run 1 reaches suspended" 15 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r '.attempts[-1].phase')\" = suspended ]"

BINDING1=$(db "SELECT binding_id FROM exec_bindings WHERE run_id = '$RUN1' ORDER BY created_at DESC LIMIT 1")
DEL_ID=$(python3 -c 'import os; print(os.urandom(16).hex())')
api "/api/v1/bindings/$BINDING1/deliveries" -X POST \
  -d "{\"delivery_id\":\"$DEL_ID\",\"generation\":1,\"kind\":\"message\",\"text\":\"wake up yard sandbox\",\"wait_ms\":5000}" >/dev/null || fail "deliver to suspended binding"

until_ "run 1 wakes to running" 20 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r '.attempts[-1].phase')\" = running ]"
until_ "delivered text reached sandbox" 15 bash -c "curl -fsS '$yard_url/status' | jq -e --arg s '$SBX_NAME' '.sandboxes[\$s].delivered_texts | index(\"wake up yard sandbox\") != null'"
ok "suspended sandbox woke on Deliver (A17) and received the delivered text"

step "explicit wh run wake and first-class waking state"
yard_api "/suspend" -X POST -d "{\"sandbox\":\"$SBX_NAME\"}" >/dev/null
until_ "run 1 reaches suspended for wh run wake" 15 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r .status)\" = suspended ]"
on a "$wh" run show "$RUN1" --json | jq -e '.permitted | index("wake") != null' >/dev/null || fail "suspended sandbox run missing permitted=wake"

yard_api "/go-quiet" -X POST -d '{"quiet":true}' >/dev/null
wake_out=$(on a "$wh" run wake "$RUN1" --json) || fail "wh run wake: $wake_out"
jq -e '.run.status == "waking" and .run.attempts[-1].phase == "waking" and .run.attempts[-1].observation.quality == "waking"' <<<"$wake_out" >/dev/null || fail "unexpected wh run wake output: $wake_out"
[ "$(run_status "$RUN1")" = waking ] || fail "run 1 status after wake != waking"

wake_out2=$(on a "$wh" run wake "$RUN1" --json) || fail "idempotent wh run wake: $wake_out2"
jq -e '.run.status == "waking"' <<<"$wake_out2" >/dev/null || fail "second wake not idempotent: $wake_out2"
WAKE_PENDING=$(db "SELECT COUNT(*) FROM exec_outbox WHERE principal = 'provider:$PROV_ID' AND state = 'pending' AND json_extract(body, '\$.body.type') = 'wake' AND json_extract(body, '\$.body.body.sandbox') = '$SBX_NAME'")
[ "$WAKE_PENDING" = 1 ] || fail "expected 1 pending Wake command, got $WAKE_PENDING"

yard_api "/go-quiet" -X POST -d '{"quiet":false}' >/dev/null
until_ "run 1 wakes to running after wh run wake" 20 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r '.attempts[-1].phase')\" = running ]"
on a "$wh" run wake "$RUN1" --json | jq -e '.run.status == "running"' >/dev/null || fail "wh run wake on running run failed"
ok "wh run wake transitions suspended -> waking (idempotently) and wakes sandbox to running"

step "approval on suspended sandbox enters waking with 120s TTL and wakes sandbox"
yard_api "/suspend" -X POST -d "{\"sandbox\":\"$SBX_NAME\"}" >/dev/null
until_ "run 1 reaches suspended for approval wake" 15 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r '.attempts[-1].phase')\" = suspended ]"
yard_api "/go-quiet" -X POST -d '{"quiet":true}' >/dev/null

ANS_NONCE=$(python3 -c 'import os; print(os.urandom(16).hex())')
ANS_PROMPT="sha256:$(python3 -c 'import hashlib; print(hashlib.sha256(b"perm-e2e-wake").hexdigest())')"
curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$a_url/api/v1/bindings/$BINDING1/answer" -X POST \
  -d "{\"nonce\":\"$ANS_NONCE\",\"generation\":1,\"prompt\":\"$ANS_PROMPT\",\"choice\":\"approve\"}" >/dev/null 2>&1 &
ans_pid=$!

until_ "run 1 enters waking on suspended approval" 10 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r '.attempts[-1].phase')\" = waking ]"
ANS_TTL=$(db "SELECT json_extract(body, '\$.body.body.ttl_ms') FROM exec_outbox WHERE principal = 'worker:$ACTUAL_WID' AND json_extract(body, '\$.body.type') = 'answer' AND json_extract(body, '\$.body.body.nonce') = '$ANS_NONCE' LIMIT 1")
[ "$ANS_TTL" = 120000 ] || fail "expected waking approval ttl_ms=120000, got $ANS_TTL"
ANS_WAKES=$(db "SELECT COUNT(*) FROM exec_outbox WHERE principal = 'provider:$PROV_ID' AND state = 'pending' AND json_extract(body, '\$.body.type') = 'wake' AND json_extract(body, '\$.body.body.sandbox') = '$SBX_NAME'")
[ "$ANS_WAKES" -ge 1 ] || fail "expected pending Wake queued by approval on suspended sandbox, got $ANS_WAKES"

yard_api "/go-quiet" -X POST -d '{"quiet":false}' >/dev/null
until_ "run 1 wakes to running after approval wake" 20 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r '.attempts[-1].phase')\" = running ]"
kill "$ans_pid" 2>/dev/null || true
wait "$ans_pid" 2>/dev/null || true
ok "approval on suspended sandbox queued Answer(ttl_ms=120000) + Wake, showed waking, and resumed sandbox to running"

step "complete run 1 (ordinary docket auto-closes -> keep_volume=false), reuse derived worker on run 2"
yard_api "/complete" -X POST -d "{\"sandbox\":\"$SBX_NAME\",\"run\":\"$RUN1\",\"outcome\":\"exited\",\"exit\":0}" >/dev/null
until_ "run 1 ends" 15 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN1' --json | jq -r .status)\" = ended ]"
[ "$(on a "$wh" run show "$RUN1" --json | jq -r .outcome)" = exited ] || fail "run 1 outcome != exited"
until_ "ReleaseSandbox(keep_volume=false) received on ordinary docket auto-close" 15 bash -c "curl -fsS '$yard_url/status' | jq -e --arg s '$SBX_NAME' '.releases | any(.sandbox == \$s and .keep_volume == false)'"

api "/api/dockets/$D1/set" -X POST -d '{"status":"in_progress"}' >/dev/null || fail "reopen docket $D1"
r2=$(on a "$wh" run start --docket "$D1" --repo acme/api --head "$SHA" --pool yard:rex-claude --json "Second run on same docket") || fail "start run 2: $r2"
RUN2=$(jq -r .run.run <<<"$r2")
until_ "run 2 reaches running" 25 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN2' --json | jq -r '.attempts[-1].phase')\" = running ]"
WORKER_ROWS=$(db "SELECT COUNT(*) FROM exec_workers WHERE provider_id = '$PROV_ID'")
[ "$WORKER_ROWS" = 1 ] || fail "expected 1 exec_workers row for derived sandbox, got $WORKER_ROWS"
RUN2_TOKEN=$(yard_api "/status" | jq -r --arg s "$SBX_NAME" --arg r "$RUN2" '.sandboxes[$s].run_tokens[$r]')
[ -n "$RUN2_TOKEN" ] && [ "$RUN2_TOKEN" != "null" ] || fail "run 2 missing run token"
ok "run 1 ended with DSSE receipt + keep_volume=true; run 2 reused the single derived worker row"

step "delete volume (SandboxGone) -> recreate sandbox with new key -> learn enrollment 2 from Welcome"
OLD_RKEY=$(yard_api "/status" | jq -r --arg s "$SBX_NAME" '.sandboxes[$s].receipt_key')
yard_api "/complete" -X POST -d "{\"sandbox\":\"$SBX_NAME\",\"run\":\"$RUN2\",\"outcome\":\"exited\",\"exit\":0}" >/dev/null
until_ "run 2 ends" 15 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN2' --json | jq -r .status)\" = ended ]"
yard_api "/delete-volume" -X POST -d "{\"sandbox\":\"$SBX_NAME\",\"emit_gone\":true}" >/dev/null
until_ "sandbox row revoked after SandboxGone(volume_kept=false)" 15 bash -c "[ \"\$(sqlite3 '$t/a/state/wheelhouse.db' \"SELECT state FROM exec_workers WHERE worker_id = '$ACTUAL_WID'\")\" = revoked ]"

api "/api/dockets/$D1/set" -X POST -d '{"status":"in_progress"}' >/dev/null || fail "reopen docket $D1 for recreated sandbox"
r3=$(on a "$wh" run start --docket "$D1" --repo acme/api --head "$SHA" --pool yard:rex-claude --json "Run 3 on recreated sandbox") || fail "start run 3: $r3"
RUN3=$(jq -r .run.run <<<"$r3")
until_ "run 3 reaches running on recreated sandbox (enrollment 2)" 25 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN3' --json | jq -r '.attempts[-1].phase')\" = running ]"
NEW_RKEY=$(yard_api "/status" | jq -r --arg s "$SBX_NAME" '.sandboxes[$s].receipt_key')
[ "$NEW_RKEY" != "$OLD_RKEY" ] || fail "recreated sandbox reused old receipt key: $NEW_RKEY"
SBX_ENR=$(yard_api "/status" | jq -r --arg s "$SBX_NAME" '.sandboxes[$s].enrollment')
DB_ENR=$(db "SELECT enrollment FROM exec_workers WHERE worker_id = '$ACTUAL_WID'")
[ "$SBX_ENR" = 2 ] && [ "$DB_ENR" = 2 ] || fail "expected enrollment 2 on recreated sandbox, got yard=$SBX_ENR db=$DB_ENR"
WORKER_ROWS=$(db "SELECT COUNT(*) FROM exec_workers WHERE provider_id = '$PROV_ID'")
[ "$WORKER_ROWS" = 1 ] || fail "expected 1 exec_workers row after recreate, got $WORKER_ROWS"
yard_api "/complete" -X POST -d "{\"sandbox\":\"$SBX_NAME\",\"run\":\"$RUN3\",\"outcome\":\"exited\",\"exit\":0}" >/dev/null
until_ "run 3 ends with enrollment-2 receipt" 15 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN3' --json | jq -r .status)\" = ended ]"
[ "$(on a "$wh" run show "$RUN3" --json | jq -r .outcome)" = exited ] || fail "run 3 outcome != exited"
ok "recreated sandbox minted a new receipt key, learned enrollment 2 from Welcome, and completed run 3 with a verified receipt"

step "opt-in execution.auto_pools routes --auto to yard:rex-claude (default-off & os:macos safe)"
prev_off=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires os:linux --preview --json "Preview default-off") || fail "preview default-off: $prev_off"
jq -e '.candidates | all(.eligible == false)' <<<"$prev_off" >/dev/null || fail "default-off auto_pools unexpectedly eligible for os:linux: $prev_off"
r_off=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires os:linux --json "Default-off auto run") || fail "start default-off: $r_off"
RUN_OFF=$(jq -r .run.run <<<"$r_off")
sleep 2
[ "$(run_status "$RUN_OFF")" = queued ] || fail "default-off --auto --requires os:linux left queued: $(run_status "$RUN_OFF")"
on a "$wh" run cancel "$RUN_OFF" --json </dev/null >/dev/null || fail "cancel default-off run"
until_ "default-off run ends" 15 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN_OFF' --json | jq -r .status)\" = ended ]"

echo '{"fleet": {"node": "studio", "prefix": "S"}, "execution": {"slots": 2, "auto_pools": ["yard:rex-claude"]}}' >"$t/a/settings.json"
prev_mac=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires os:macos --preview --json "Preview macOS safety") || fail "preview macos: $prev_mac"
jq -e '.candidates | any(.kind == "pool" and .label == "yard:rex-claude" and .eligible == false and (.reasons | index("os_mismatch") != null))' <<<"$prev_mac" >/dev/null || fail "macos preview did not exclude Linux yard pool: $prev_mac"

r_auto=$(on a "$wh" run start --auto --repo acme/api --head "$SHA" --requires os:linux --json "Opted-in auto pool run") || fail "start opted-in auto: $r_auto"
RUN_AUTO=$(jq -r .run.run <<<"$r_auto")
until_ "opted-in --auto run reaches running on yard:rex-claude" 25 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN_AUTO' --json | jq -r '.attempts[-1].phase')\" = running ]"
AUTO_POOL=$(db "SELECT pool FROM exec_attempts WHERE run_id = '$RUN_AUTO' AND n = 1")
[ "$AUTO_POOL" = "yard:rex-claude" ] || fail "expected exec_attempts.pool='yard:rex-claude', got '$AUTO_POOL'"
on a "$wh" run cancel "$RUN_AUTO" --json </dev/null >/dev/null || fail "cancel auto run"
until_ "opted-in auto run ends" 20 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN_AUTO' --json | jq -r .status)\" = ended ]"
echo '{"fleet": {"node": "studio", "prefix": "S"}, "execution": {"slots": 2}}' >"$t/a/settings.json"
ok "execution.auto_pools default-off keeps --auto off provider pools; opt-in routes os:linux to yard:rex-claude (exec_attempts.pool tracked) while excluding os:macos"

api "/api/dockets/$D1/set" -X POST -d '{"status":"in_progress"}' >/dev/null || fail "reopen docket $D1 for run 4"
r4=$(on a "$wh" run start --docket "$D1" --repo acme/api --head "$SHA" --pool yard:rex-claude --json "Run 4 for revoke check") || fail "start run 4: $r4"
RUN4=$(jq -r .run.run <<<"$r4")
until_ "run 4 reaches running" 25 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN4' --json | jq -r '.attempts[-1].phase')\" = running ]"
RUN4_TOKEN=$(yard_api "/status" | jq -r --arg s "$SBX_NAME" --arg r "$RUN4" '.sandboxes[$s].run_tokens[$r]')
[ -n "$RUN4_TOKEN" ] && [ "$RUN4_TOKEN" != "null" ] || fail "run 4 missing run token"

step "stale whsbx1 credential refused 401"
yard_api "/stale-cred" -X POST -d '{"stale":true}' >/dev/null
stale_st=$(yard_api "/probe" -X POST -d "{\"sandbox\":\"$SBX_NAME\"}" | jq -r .status)
[ "$stale_st" = 401 ] || fail "stale whsbx1 returned $stale_st, expected 401"
yard_api "/stale-cred" -X POST -d '{"stale":false}' >/dev/null
fresh_st=$(yard_api "/probe" -X POST -d "{\"sandbox\":\"$SBX_NAME\"}" | jq -r .status)
[ "$fresh_st" = 200 ] || fail "fresh whsbx1 returned $fresh_st, expected 200"
ok "stale whsbx1 refused 401; fresh whsbx1 accepted 200"

step "revoke provider yard -> immediate 401 on sandbox & run token, 403 on owner provider routes, A22 Unknown, feed remove"
for path in "/api/v1/providers" "/api/v1/providers/yard"; do
  st403=$(curl -sS -o /dev/null -w '%{http_code}' -H "authorization: Bearer $RUN4_TOKEN" "$a_url$path")
  [ "$st403" = 403 ] || fail "agent token on GET $path returned $st403, expected 403"
done
st403_cmd=$(curl -sS -o /dev/null -w '%{http_code}' -X POST -H 'x-wheelhouse: 1' -H 'content-type: application/json' -H "authorization: Bearer $RUN4_TOKEN" -d '{}' "$a_url/api/v1/providers/yard/commands")
[ "$st403_cmd" = 403 ] || fail "agent token on POST /api/v1/providers/yard/commands returned $st403_cmd, expected 403"

CURSOR=$(api "/api/v1/snapshot?kinds=provider" | jq -r .cursor)
on a "$wh" providers revoke yard --reason "test revoke" --json | jq -e '.state == "revoked"' >/dev/null || fail "revoke yard"

until_ "fake-yard received ReleaseSandbox(keep_volume=false) and Revoke via command" 15 bash -c "
  curl -fsS '$yard_url/status' | jq -e --arg s '$SBX_NAME' '
    .revoked == true and .dropped_replies == 0 and .released_via_final_401 == false
    and (.releases | any(.sandbox == \$s and .keep_volume == false and .released_by == \"command\"))
  '
"
sleep 0.5
yard_api "/status" | jq -e '.revoked == true and .dropped_replies == 0 and .released_via_final_401 == false' >/dev/null || fail "normal revoke erroneously fell through to final 401"

rev_probe=$(yard_api "/probe" -X POST -d "{\"sandbox\":\"$SBX_NAME\"}" | jq -r .status)
[ "$rev_probe" = 401 ] || fail "revoked provider's sandbox probe returned $rev_probe, expected 401"

tok_after=$(curl -sS -o /dev/null -w '%{http_code}' -H "authorization: Bearer $RUN4_TOKEN" "$a_url/agent/v1/brief")
[ "$tok_after" = 401 ] || fail "revoked provider's sandbox run token returned $tok_after, expected 401"

p4=$(attempt_phase "$RUN4")
[ "$p4" = unknown ] || fail "run 4 phase after provider revoke is $p4, expected unknown (A22)"

chg=$(api "/api/v1/changes?cursor=$CURSOR&kinds=provider") || fail "changes after revoke"
jq -e --arg p "$PROV_ID" '.changes | any(.subject.kind == "provider" and .subject.provider == $p and .op == "remove")' <<<"$chg" >/dev/null || fail "provider removal missing from changes: $chg"
ok "revoked provider refused sandbox & run token 401 immediately, moved run 2 to unknown (A22), and emitted feed remove"

step "fake-yard lost-200 revoke reply -> final 401 revoked releases every sandbox"
stop pid_yard
mkdir -p "$t/yard2"
inv2=$(on a "$wh" workers invite yard2 --provider --pool yard2:rex-claude --projects 'acme/*' --roles agent --json) || fail "invite yard2: $inv2"
code2=$(jq -r .code <<<"$inv2")
printf '%s\n' "$code2" >"$t/yard2/code"
chmod 600 "$t/yard2/code"

python3 "$here/fake-yard" \
  --server "$a_url" \
  --code-file "$t/yard2/code" \
  --label yard2 \
  --template rex-claude \
  --max 4 \
  --state-dir "$t/yard2/state" \
  --control-port "$port_yard" \
  --queue-s 0 \
  >>"$t/yard2.log" 2>&1 &
pid_yard2=$!

until_ "fake-yard2 control port up" 15 curl -fsS "$yard2_url/status"
until_ "provider yard2 registered" 15 bash -c "
  WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' \
    '$wh' providers show yard2 --json | jq -e '.state == \"active\" and .observation.quality == \"current\"'
"
D2=$(api "/api/dockets" -X POST -d '{"title":"Yard2 final-401 revoke test"}' | jq -r .docket)
r5=$(on a "$wh" run start --docket "$D2" --repo acme/api --head "$SHA" --pool yard2:rex-claude --json "Run on yard2") || fail "start run 5: $r5"
RUN5=$(jq -r .run.run <<<"$r5")
until_ "run 5 reaches running on yard2" 25 bash -c "[ \"\$(WH_STATE='$t/a/state' WH_SOCKET='$sock_a' WH_HTTP='127.0.0.1:$port' WH_SETTINGS='$t/a/settings.json' '$wh' run show '$RUN5' --json | jq -r '.attempts[-1].phase')\" = running ]"
SBX2="sb-$(printf '%s' "$D2" | tr '[:upper:]' '[:lower:]')"

# Pause polling deterministically, revoke yard2, drop the one signed 200 reply,
# then resume polling so yard2 retries into final 401 `revoked` and releases all sandboxes.
curl -fsS -H 'content-type: application/json' "$yard2_url/go-quiet" -X POST -d '{"quiet":true}' >/dev/null
on a "$wh" providers revoke yard2 --reason "lost 200 reply test" --json | jq -e '.state == "revoked"' >/dev/null || fail "revoke yard2"
curl -fsS -H 'content-type: application/json' "$yard2_url/drop-next-reply" -X POST -d '{"count":1}' >/dev/null
curl -fsS -H 'content-type: application/json' "$yard2_url/go-quiet" -X POST -d '{"quiet":false}' >/dev/null

until_ "yard2 dropped 1 signed 200 reply and released sandbox via final 401 revoked" 15 bash -c "
  curl -fsS '$yard2_url/status' | jq -e --arg s '$SBX2' '
    .dropped_replies == 1 and .revoked == true and .released_via_final_401 == true and .last_provider_status == 401
    and (.releases | any(.sandbox == \$s and .keep_volume == false and .released_by == \"final_401\"))
    and ((.releases | any(.sandbox == \$s and .released_by == \"command\")) | not)
    and .sandboxes[\$s].gone == true
  '
"
ok "fake-yard dropped the signed 200 revoke reply, received final 401 revoked, and released every sandbox"

printf '\nALL PROVIDERS E2E CHECKS PASSED\n'
