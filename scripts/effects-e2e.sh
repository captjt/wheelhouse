#!/usr/bin/env bash
# Fleet v2 M4 qualification end to end (docs/fleet-v2.md §15.4, §25, §26, §29.4):
# drives T13, T14, T15, T20 (provider half), and all 6 M4 kill points
# (`checkpoint.cut`, `results.admit`, `lineage.move`, `publisher.sending`,
# `publisher.sent`, `publisher.confirmed`) through the CLI, the owner API, and
# the change feed — never through SQLite — on scratch hubs with stand-ins
# (fake-rex, fake-gh with fault flags, and local bare origins via WH_GIT_BASE).
#
# Runs three independent groups in parallel so the real 120 s ABSENCE_AFTER_MS
# lookup windows overlap without altering product timing:
#   Group A (PORT+0, PORT+1): T13 (dirty build checkpoint restore to an empty
#     eligible worker, blocked unsafe handoffs, checkpoint.cut, lineage.move) +
#     T15 (full Build lifecycle, fail after push before PR response via
#     publisher.sent, PR reuse, address round, wall/head checks, no merge).
#   Group B (PORT+2, PORT+3): T14 (blind review across two hosts, independent
#     contexts, partial drafts, changed head Refresh + delta, results.admit,
#     checker-only refresh, ask/rule/auto post policies, missing-marker lookup,
#     list-5xx lookup failure, drop-after-write recovery, zero duplicates).
#   Group C (PORT+4, PORT+5):
#     C1 (PORT+4): T20 provider half (restart + `wh store restore` rollback
#       after partially completed 3-effect chain, Proposed kept Proposed, feed
#       410 + resnapshot, single effective publisher reconciliation manifest).
#     C2 (PORT+5): publisher.sending (on push, real 120 s absence proof -> E10
#       -> E5 -> E6) + publisher.confirmed (on pr_create -> boot hook redrive).
#
#   scripts/effects-e2e.sh         # exits non-zero on first failure
#   KEEP=1 scripts/effects-e2e.sh  # keep scratch directory on exit
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
t=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/wh-effects.XXXXXX")" && pwd -P)
port0=${PORT:-7810}

# shellcheck source=scripts/m4-e2e-lib.sh
. "$here/m4-e2e-lib.sh"

# Top-level fail (subshells override with group-specific diagnostics).
fail() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }

cleanup() {
  local pf pid sf s
  for pf in "$t"/*/pid* "$t"/*/*/pid*; do
    [ -f "$pf" ] || continue
    pid=$(cat "$pf" 2>/dev/null || true)
    m4_stop_pid "$pid"
  done
  for sf in "$t"/*/sock* "$t"/*/*/sock*; do
    [ -f "$sf" ] || continue
    s=$(cat "$sf" 2>/dev/null || true)
    [ -z "$s" ] || { pkill -f -- "--socket $s" 2>/dev/null || true; rm -f "$s"; }
  done
  if [ -n "${KEEP:-}" ]; then
    echo "kept $t"
  else
    rm -rf "$t" 2>/dev/null || { sleep 1; rm -rf "$t"; }
  fi
}
trap cleanup EXIT

plain="$root/target/release/wh"
wh="$root/target/release/faults/wh"
if [ -z "${WH_E2E_BUILT:-}" ] || [ ! -x "$wh" ] || [ ! -x "$plain" ]; then
  cargo build --release --quiet --features faults --manifest-path "$root/Cargo.toml"
  mkdir -p "${wh%/wh}"
  cp "$plain" "$wh"
  cargo build --release --quiet --manifest-path "$root/Cargo.toml"
fi
command -v luajit >/dev/null || [ -x /opt/homebrew/bin/luajit ] || fail "effects-e2e needs LuaJIT (brew install luajit)"

# Scrub ambient agent/session env once for all groups.
unset CLAUDE_CONFIG_DIR CODEX_HOME REX_SESSION REX_BLOCK REX_CLIENT REX_SERVER \
  HC_TERMINAL_ID HC_SCOPE HC_TERMINAL_SOCKET WH_SETTINGS LINEAR_API_KEY WH_FAULT

# --- Binary hygiene: release binary carries none of M4's 6 kill points --------
step "release binary hygiene: M4 kill points absent from plain release, present in faults build"
m4_points=(checkpoint.cut results.admit lineage.move publisher.sending publisher.sent publisher.confirmed)
for p in "${m4_points[@]}" "a fault point aborts the hub here"; do
  if grep -q -a -F -- "$p" "$plain"; then
    fail "plain release binary carries M4 kill point: $p"
  fi
  grep -q -a -F -- "$p" "$wh" || fail "faults binary missing M4 kill point: $p"
done
ok "plain release has 0 M4 kill points; faults binary has all ${#m4_points[@]}"

# Shared helper: query change feed from cursor and assert a subject/kind match.
feed_snapshot_cursor() { # base
  api "$1/api/v1/snapshot" | jq -r '.cursor'
}
feed_status_for() { # base cursor
  curl -s -o /dev/null -w '%{http_code}' -H 'x-wheelhouse: 1' "$1/api/v1/changes?cursor=$2"
}
feed_changes_since() { # base cursor
  api "$1/api/v1/changes?cursor=$2"
}
write_valid_plan() { # worktree summary
  mkdir -p "$1/.tmp"
  cat >"$1/.tmp/plan.md" <<EOF
## Intent
$2

## Acceptance
- [ ] Meets acceptance criteria

## Approach
Implement cleanly with tests.

## Out of scope
- Unrelated refactors
EOF
}

# ==============================================================================
# GROUP A: T13 + T15 + checkpoint.cut + lineage.move + publisher.sent
# ==============================================================================
run_group_a() {
  local g="$t/a"
  local port_a=$((port0 + 0))
  local port_b=$((port0 + 1))
  local base="http://127.0.0.1:$port_a"
  local sock_a sock_b
  sock_a=$(mktemp -u /tmp/wh-eff-a0.XXXX).sock
  sock_b=$(mktemp -u /tmp/wh-eff-a1.XXXX).sock
  mkdir -p "$g/home" "$g/gh" "$g/state" "$g/checkout" "$g/b"
  printf '%s' "$sock_a" >"$g/sock-a"
  printf '%s' "$sock_b" >"$g/sock-b"
  echo you >"$g/gh/login"

  fail() {
    printf '\n[Group A] FAIL: %s\n' "$*" >&2
    printf '\n[Group A] Build tasks: %s\n' "$(api "$base/api/build" 2>/dev/null)" >&2
    printf '\n[Group A] Effects: %s\n' "$(api "$base/api/v1/effects" 2>/dev/null)" >&2
    printf '\n[Group A] Lineage D-1: %s\n' "$(api "$base/api/v1/lineages/build:D-1" 2>/dev/null)" >&2
    printf '\n[Group A] Studio log (tail -35):\n' >&2
    tail -35 "$g/hub-a.log" >&2 || true
    printf '\n[Group A] Worker mbp log (tail -25):\n' >&2
    tail -25 "$g/b/hub.log" >&2 || true
    exit 1
  }

  # Local bare origins: acme/api (D-1) and acme/reuse (D-2 PR reuse).
  local origin_api="$g/origin/acme/api.git"
  local origin_reuse="$g/origin/acme/reuse.git"
  git init --bare --quiet -b main "$origin_api"
  git init --bare --quiet -b main "$origin_reuse"
  git clone --quiet "$origin_api" "$g/checkout/api" 2>/dev/null
  (
    cd "$g/checkout/api"
    git config user.email you@example.com
    git config user.name You
    printf 'export function deliver() { /* TODO */ }\n' >deliver.ts
    printf '# acme/api\n' >README.md
    git add . && git commit --quiet -m "chore: seed api"
    git push --quiet origin HEAD:main
  )
  git clone --quiet "$origin_reuse" "$g/checkout/reuse" 2>/dev/null
  (
    cd "$g/checkout/reuse"
    git config user.email you@example.com
    git config user.name You
    printf 'export function run() {}\n' >app.ts
    git add . && git commit --quiet -m "chore: seed reuse"
    git push --quiet origin HEAD:main
  )

  jq -nc --arg home "$g/home" '{sessions: [], home: $home, host_id: "host-a-studio", instance_id: "rex-boot-1"}' >"$g/rex-a.json"
  jq -nc '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0}' >"$g/hc.json"
  echo '{"fleet": {"node": "studio", "prefix": "D"}}' >"$g/settings-a.json"

  cat >"$g/build.lua" <<EOF
return {
  repos = {
    ["acme/api"] = {
      checkout = "$g/checkout/api",
      checks = {
        test = "! grep -q TODO deliver.ts",
        lint = { run = "echo 'style: one nit' >&2; exit 1", required = false },
      },
    },
    ["acme/reuse"] = {
      checkout = "$g/checkout/reuse",
      checks = { test = "true" },
    },
  },
  prereview = { reviewers = { "codex", "pi" } },
}
EOF

  export HOME="$g/home" USER=you WH_STATE="$g/state" WH_SOCKET="$sock_a" WH_HTTP="127.0.0.1:$port_a" \
    WH_SETTINGS="$g/settings-a.json" WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_RUNTIME=rex \
    WH_REX="$here/fake-rex" WH_WORLD="$g/rex-a.json" WH_HC="$here/fake-hc" WH_HC_WORLD="$g/hc.json" \
    WH_HERDR_APP=/usr/bin/true WH_GH="$here/fake-gh" WH_FAKE_GH="$g/gh" WH_GIT_BASE="$g/origin" \
    WH_BUILD_CONFIG="$g/build.lua" WH_REVIEW_CONFIG="$g/none.lua" WH_BUILD_DATA="$g/build" \
    WH_BUILD_POLL_SECONDS=2 WH_LOOP_STEP_MS=250

  start_studio() { # [WH_FAULT value]
    local flt=${1:-}
    WH_FAULT="$flt" "$wh" serve >>"$g/hub-a.log" 2>&1 &
    printf '%s' "$!" >"$g/pid-a"
    m4_wait_hub "$base" 60 || fail "studio hub didn't start (WH_FAULT=${flt:-none})"
    m4_wait_embedded_worker "$base" 60 >/dev/null || fail "studio embedded worker didn't become active"
  }
  stop_studio() {
    m4_stop_pid "$(cat "$g/pid-a" 2>/dev/null || true)"
    rm -f "$g/pid-a"
  }
  task_of() { api "$base/api/build" | jq -c --arg d "$1" '.tasks[] | select(.docket == $d)'; }
  until_task() { # docket what jq-filter
    for _ in $(seq 120); do
      task_of "$1" | jq -e "$3" >/dev/null 2>&1 && return 0
      sleep 0.5
    done
    fail "$1: $2"
  }
  ask_id_of() { # docket option
    api "$base/api/state" | jq -r --arg d "$1" --arg o "$2" '[.messages[] | select(.docket == $d and (.options | index($o)))][0].id // empty'
  }
  answer_of() { # docket option
    local id=""
    for _ in $(seq 60); do
      id=$(ask_id_of "$1" "$2")
      [ -n "$id" ] && break
      sleep 0.5
    done
    [ -n "$id" ] || fail "$1: no ask offers \"$2\""
    api -X POST "$base/api/messages/$id/reply" -d "$(jq -nc --arg c "$2" '{body: "", choice: $c}')" >/dev/null
  }
  pass_checker() { # docket builder_wt summary
    local dk=$1 bwt=$2 sum=$3 n cwt
    n=$(task_of "$dk" | jq -r .check_n)
    cwt=$(m4_wait_role_cwd "$base" "$dk" checker checker ".tmp/inputs/brief/check.md" "$g/rex-a.json" "$g/rex-b.json")
    [ "$cwt" != "$bwt" ] || fail "$dk: checker ran in builder's worktree ($cwt)"
    mkdir -p "$cwt/.tmp/check"
    jq -nc --arg s "$sum" '{verdict: "pass", summary: $s, findings: []}' >"$cwt/.tmp/check/check-$n.json"
    say_in "$cwt" CHECKED checker-status.txt
  }

  # 1. Start studio armed with checkpoint.cut, enroll empty eligible worker mbp (no local clones).
  step "[A] T13: start studio (WH_FAULT=checkpoint.cut) + empty eligible worker mbp"
  start_studio "checkpoint.cut"
  # Enroll mbp initially with reviewer-only role to prove ineligible-target refusal, then grant builder.
  m4_start_enrolled_worker "$wh" "$base" mbp "$g/b" "$port_b" "$sock_b" "$g/rex-b.json" "$g/home" \
    "reviewer,checker,agent" '*' "$g/pid-b" "$g/wid-b" "$g/none.lua"
  local mbp_id
  mbp_id=$(cat "$g/wid-b")
  [ ! -d "$g/b/checkout" ] || fail "mbp must be an empty worker without a pre-cloned checkout"
  ok "[A] studio running (WH_FAULT=checkpoint.cut); empty worker mbp enrolled ($mbp_id)"

  # 2. Start D-1 planning on studio; verify active old writer blocks move (409).
  step "[A] T13: active old writer blocks handoff + dirty worktree + checkpoint.cut kill point"
  api -X POST "$base/api/dockets" -d '{"title": "Retry failed webhook deliveries"}' >/dev/null
  api -X POST "$base/api/dockets/D-1/intent" -d '{"body": "Failed deliveries retry with backoff.\n\n## Acceptance\n- [ ] A 5xx is retried up to 3 times"}' >/dev/null
  api -X POST "$base/api/build/start" -d '{"from": "D-1", "repo": "acme/api"}' >/dev/null
  until_task D-1 "planner starts" '.state == "active" and .phase == "planning" and .engine == "v2"'
  local wt
  wt=$(m4_wait_role_cwd "$base" D-1 builder builder ".tmp/inputs/brief/plan.md" "$g/rex-a.json")

  # Active old writer refusal (T13).
  local busy_code
  busy_code=$(curl -s -o "$g/busy.body" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
    -X POST "$base/api/v1/lineages/build:D-1/commands" \
    -d '{"command_id":"00000000000000000000000000000011","action":"move","reason":"must be blocked while active"}')
  [ "$busy_code" = 409 ] || fail "move while writer active returned HTTP $busy_code instead of 409: $(cat "$g/busy.body")"
  jq -e '.error.code == "invalid_state" and (.error.message | startswith("lineage_busy:"))' "$g/busy.body" >/dev/null ||
    fail "unexpected 409 body for active writer: $(cat "$g/busy.body")"

  # Make dirty local edits in studio's writable worktree before finishing plan:
  # tracked modification, executable 0755 file, untracked file, and deleted tracked file.
  printf 'export function deliver() { /* dirty edit v1; TODO remove */ }\n' >"$wt/deliver.ts"
  mkdir -p "$wt/scripts" "$wt/notes"
  printf '#!/bin/sh\necho dirty-exec-ok\n' >"$wt/scripts/check.sh"
  chmod 0755 "$wt/scripts/check.sh"
  printf 'keep these local edits intact across worker handoff\n' >"$wt/notes/wip.txt"
  rm "$wt/README.md"
  local pre_head h_deliver h_script h_wip
  pre_head=$(at "$wt")
  h_deliver=$(shasum -a 256 "$wt/deliver.ts" | awk '{print $1}')
  h_script=$(shasum -a 256 "$wt/scripts/check.sh" | awk '{print $1}')
  h_wip=$(shasum -a 256 "$wt/notes/wip.txt" | awk '{print $1}')

  # Finish plan -> planner run finishes -> checkpoint.cut fires and aborts studio!
  write_valid_plan "$wt" "Retry 5xx responses with capped backoff."
  say_in "$wt" PLAN_READY status.txt
  m4_wait_fault "$(cat "$g/pid-a")" "checkpoint.cut" "$g/hub-a.log" 60 || fail "studio did not abort at checkpoint.cut"
  rm -f "$g/pid-a"
  ok "[A] studio aborted at checkpoint.cut (SIGABRT + fault log) after dirty worktree blob upload"

  # Restart studio unarmed -> recover_pending re-cuts dirty checkpoint and journals CheckpointReady!
  start_studio ""
  for _ in $(seq 80); do
    api "$base/api/v1/runs?docket=D-1" 2>/dev/null | jq -e '[.runs[] | select(.role.kind == "builder" and .status != "ended")] | length == 0' >/dev/null 2>&1 \
      && "$wh" lineage show build:D-1 --json 2>/dev/null | jq -e --arg tip "$pre_head" '.checkpoint != null and .checkpoint.tip == $tip' >/dev/null 2>&1 && break
    sleep 0.25
  done
  "$wh" lineage show build:D-1 --json | jq -e --arg tip "$pre_head" '.checkpoint != null and .checkpoint.tip == $tip' >/dev/null ||
    fail "checkpoint.cut recovery did not admit verified checkpoint at $pre_head: $("$wh" lineage show build:D-1 --json)"
  ok "[A] checkpoint.cut recovered: verified dirty checkpoint admitted at $(s7 "$pre_head")"

  # 3. Verify blocked unsafe handoffs: stale expected_checkpoint + lineage.move kill point.
  step "[A] T13: bogus expected_checkpoint refused; lineage.move kill point"
  local bad_cp_code
  bad_cp_code=$(curl -s -o "$g/badcp.body" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
    -X POST "$base/api/v1/lineages/build:D-1/commands" \
    -d '{"command_id":"00000000000000000000000000000012","action":"move","expected_checkpoint":"sha256:0000000000000000000000000000000000000000000000000000000000000000","reason":"stale"}')
  [ "$bad_cp_code" = 409 ] || fail "stale expected_checkpoint returned HTTP $bad_cp_code instead of 409: $(cat "$g/badcp.body")"

  # Restart studio armed with WH_FAULT=lineage.move (mbp still lacks builder role for step 4 refusal proof).
  stop_studio
  start_studio "lineage.move"
  local prev cp_digest
  prev=$("$wh" lineage preview build:D-1 --json) || fail "wh lineage preview failed: $prev"
  cp_digest=$(jq -r '.expected_checkpoint // .checkpoint // empty' <<<"$prev")
  [ -n "$cp_digest" ] || fail "lineage preview returned no checkpoint: $prev"
  # Run move via CLI: commits moving at gen 2, then studio aborts at lineage.move before Prepare!
  "$wh" lineage move build:D-1 --yes --reason "T13 dirty handoff" --json >/dev/null 2>&1 || true
  m4_wait_fault "$(cat "$g/pid-a")" "lineage.move" "$g/hub-a.log" 30 || fail "studio did not abort at lineage.move"
  rm -f "$g/pid-a"
  ok "[A] studio aborted at lineage.move (SIGABRT + fault log) after committing moving at gen 2"

  # Restart studio unarmed -> lineage is moving at generation 2 with preserved checkpoint.
  start_studio ""
  "$wh" lineage show build:D-1 --json | jq -e --arg cp "$cp_digest" '.state == "moving" and .generation == 2 and .checkpoint.digest == $cp' >/dev/null ||
    fail "lineage.move recovery state wrong: $("$wh" lineage show build:D-1 --json)"
  ok "[A] lineage.move recovered: build:D-1 is moving at generation 2 with checkpoint ${cp_digest:0:19}"

  # 4. Pin acme/api to mbp BEFORE granting builder -> prove ineligible-target refusal (grant_role),
  #    then grant builder -> mbp restores dirty checkpoint bit-for-bit!
  step "[A] T13: ineligible-target refusal on mbp (grant_role), then grant builder + dirty checkpoint restore"
  api -X POST "$base/api/settings" -d '{"build": {"repos": {"acme/api": {"placement": "pin:mbp"}}}}' >/dev/null
  until_task D-1 "plan gate reached" '.phase == "plan_gate"'
  answer_of D-1 "Approve"
  until_task D-1 "builder starts on mbp" '.phase == "building"'
  local queued_bid=""
  for _ in $(seq 60); do
    queued_bid=$(api "$base/api/v1/runs?docket=D-1" 2>/dev/null | jq -r '[.runs[] | select(.role.kind == "builder" and .status == "queued")][0].run // empty')
    [ -n "$queued_bid" ] && break
    sleep 0.25
  done
  [ -n "$queued_bid" ] || fail "builder run did not queue while pinned worker mbp lacked builder role"
  api "$base/api/v1/runs/$queued_bid/placement" | jq -e --arg w "$mbp_id" '
    .code == "grant_role" and any(.candidates[]?; .worker == $w and .eligible == false and (.reasons | index("grant_role")))
  ' >/dev/null ||
    fail "placement did not record grant_role refusal for mbp: $(api "$base/api/v1/runs/$queued_bid/placement")"
  ok "[A] ineligible-target refusal proven: pinned mbp eliminated with grant_role while lacking builder"
  "$wh" workers grant mbp --projects '*' --roles builder,checker,reviewer,agent --json >/dev/null || fail "granting builder role to mbp"
  local wt_b
  wt_b=$(m4_wait_role_cwd "$base" D-1 builder builder ".tmp/inputs/brief/build.md" "$g/rex-b.json")
  "$wh" lineage show build:D-1 --json | jq -e --arg to "$mbp_id" '.state == "live" and .worker == $to and .generation == 2' >/dev/null ||
    fail "lineage build:D-1 did not become live on mbp at gen 2: $("$wh" lineage show build:D-1 --json)"
  [ "$(at "$wt_b")" = "$pre_head" ] || fail "restored HEAD $(at "$wt_b") != pre-move HEAD $pre_head"
  [ "$(shasum -a 256 "$wt_b/deliver.ts" | awk '{print $1}')" = "$h_deliver" ] || fail "restored deliver.ts bytes mismatch"
  [ "$(shasum -a 256 "$wt_b/scripts/check.sh" | awk '{print $1}')" = "$h_script" ] || fail "restored scripts/check.sh bytes mismatch"
  local mode_script
  mode_script=$(stat -f '%Lp' "$wt_b/scripts/check.sh")
  [ "$mode_script" = "755" ] || fail "restored scripts/check.sh mode is $mode_script, expected 755"
  [ "$(shasum -a 256 "$wt_b/notes/wip.txt" | awk '{print $1}')" = "$h_wip" ] || fail "restored untracked notes/wip.txt bytes mismatch"
  [ ! -e "$wt_b/README.md" ] || fail "deleted tracked file README.md reappeared on mbp"
  ok "[A] T13 passed: empty worker mbp restored dirty checkpoint (bytes, mode 755, untracked, deletion, HEAD $(s7 "$pre_head"))"

  # 5. T15 full Build: implement -> isolated checker + witnessed repeat -> blind pre-review -> open_gate.
  step "[A] T15: build on mbp -> isolated checker + witnessed repeat -> blind pre-review -> open_gate"
  printf 'export function deliver() { /* retries 5xx up to 3 times with backoff */ }\n' >"$wt_b/deliver.ts"
  git -C "$wt_b" add -A -- . ':!.tmp' && git -C "$wt_b" commit --quiet -m "feat(webhooks): retry 5xx with backoff"
  local head1
  head1=$(at "$wt_b")
  printf '{"title": "feat(webhooks): retry 5xx deliveries", "body": "Retries 5xx up to 3 times.", "draft": true}\n' >"$wt_b/.tmp/pr.json"
  printf '# Report\n\nImplemented retry backoff.\n' >"$wt_b/.tmp/report.md"
  say_in "$wt_b" BUILT status.txt

  until_task D-1 "D-1 enters checking" '.phase == "checking"'
  pass_checker D-1 "$wt_b" "Retry backoff matches acceptance."
  until_task D-1 "D-1 enters pre-review (after remote + control-plane witnessed check repeat)" '.phase == "prereview"'
  local pr1 pr2
  pr1=$(m4_wait_role_cwd "$base" D-1 reviewer codex ".tmp/inputs/brief/prereview.md" "$g/rex-a.json" "$g/rex-b.json")
  pr2=$(m4_wait_role_cwd "$base" D-1 reviewer pi ".tmp/inputs/brief/prereview.md" "$g/rex-a.json" "$g/rex-b.json")
  [ "$pr1" != "$wt_b" ] && [ "$pr2" != "$wt_b" ] && [ "$pr1" != "$pr2" ] || fail "pre-reviewers didn't get isolated blind workspaces"
  mkdir -p "$pr1/.tmp/prereview/1" "$pr2/.tmp/prereview/1"
  printf '{"event": "APPROVE", "summary": "Reads fine.", "findings": []}\n' >"$pr1/.tmp/prereview/1/codex.json"
  printf 'REVIEWED\n' >"$pr1/.tmp/prereview/1/codex.status"
  printf '{"event": "APPROVE", "summary": "Reads fine.", "findings": []}\n' >"$pr2/.tmp/prereview/1/pi.json"
  printf 'REVIEWED\n' >"$pr2/.tmp/prereview/1/pi.status"
  until_task D-1 "D-1 reaches open_gate" '.phase == "open_gate"'
  ok "[A] D-1 passed isolated check, witnessed check repeat, and blind pre-review; at open_gate"

  # 6. T15 kill point: fail after push, before PR response (WH_FAULT=publisher.sent@2).
  step "[A] T15: fail after push, before PR response (WH_FAULT=publisher.sent@2)"
  stop_studio
  start_studio "publisher.sent@2"
  answer_of D-1 "Open PR"
  m4_wait_fault "$(cat "$g/pid-a")" "publisher.sent@2" "$g/hub-a.log" 60 || fail "studio did not abort at publisher.sent@2"
  rm -f "$g/pid-a"
  local branch1
  # Verify push landed on bare origin and PR #45 was created in fake-gh before E6 committed!
  branch1=$(git --git-dir="$origin_api" for-each-ref --format='%(refname:short)' refs/heads/ | grep -v '^main$' | head -1)
  [ -n "$branch1" ] && [ "$(git --git-dir="$origin_api" rev-parse "$branch1")" = "$head1" ] || fail "push did not land on bare origin before publisher.sent@2"
  jq -se '[.[] | select(.kind == "pr" and .repo == "acme/api")] | length == 1' "$g/gh/writes.jsonl" >/dev/null ||
    fail "fake-gh did not record PR #45 before publisher.sent@2"
  ok "[A] studio aborted at publisher.sent@2 (SIGABRT + fault log) after push ($(s7 "$head1")) + PR create, before E6"

  # Restart studio unarmed -> push is confirmed, pr_create is unknown (publisher_restarted).
  start_studio ""
  local snap_a pr_eid
  snap_a=$(feed_snapshot_cursor "$base")
  "$wh" effect ls --docket D-1 --json | jq -e '
    any(.effects[]; .kind == "push" and .state == "confirmed") and
    any(.effects[]; .kind == "pr_create" and .state == "unknown" and .reason == "publisher_restarted")
  ' >/dev/null || fail "post-crash effect states wrong: $("$wh" effect ls --docket D-1 --json)"
  pr_eid=$("$wh" effect ls --docket D-1 --json | jq -r '.effects[] | select(.kind == "pr_create") | .effect')
  ok "[A] after restart: push=confirmed, pr_create=$pr_eid is unknown (publisher_restarted)"

  # 7. During D-1's 120 s ABSENCE_AFTER_MS window, verify T15 PR reuse on D-2 (acme/reuse).
  step "[A] T15: PR reuse on D-2 (acme/reuse) during D-1's 120 s lookup window"
  api -X POST "$base/api/dockets" -d '{"title": "Reuse existing PR"}' >/dev/null
  api -X POST "$base/api/dockets/D-2/intent" -d '{"body": "Add helper.\n\n## Acceptance\n- [ ] Helper exported"}' >/dev/null
  api -X POST "$base/api/build/start" -d '{"from": "D-2", "repo": "acme/reuse"}' >/dev/null
  until_task D-2 "D-2 starts planning" '.phase == "planning"'
  local wt2
  wt2=$(m4_wait_role_cwd "$base" D-2 builder builder ".tmp/inputs/brief/plan.md" "$g/rex-a.json" "$g/rex-b.json")
  write_valid_plan "$wt2" "Add helper."
  say_in "$wt2" PLAN_READY status.txt
  until_task D-2 "D-2 plan_gate" '.phase == "plan_gate"'
  answer_of D-2 "Approve"
  until_task D-2 "D-2 building" '.phase == "building"'
  wt2=$(m4_wait_role_cwd "$base" D-2 builder builder ".tmp/inputs/brief/build.md" "$g/rex-a.json" "$g/rex-b.json")
  printf 'export function run() { return 1; }\n' >"$wt2/app.ts"
  git -C "$wt2" add -A -- . ':!.tmp' && git -C "$wt2" commit --quiet -m "feat: return 1"
  local head2 branch2
  head2=$(at "$wt2")
  branch2=$(task_of D-2 | jq -r .branch)
  printf '{"title": "feat: return 1", "body": "Returns 1.", "draft": true}\n' >"$wt2/.tmp/pr.json"
  say_in "$wt2" BUILT status.txt
  until_task D-2 "D-2 checking" '.phase == "checking"'
  pass_checker D-2 "$wt2" "Looks good."
  until_task D-2 "D-2 prereview" '.phase == "prereview"'
  for rname in codex pi; do
    local prd
    prd=$(m4_wait_role_cwd "$base" D-2 reviewer "$rname" ".tmp/inputs/brief/prereview.md" "$g/rex-a.json" "$g/rex-b.json")
    mkdir -p "$prd/.tmp/prereview/1"
    printf '{"event": "APPROVE", "summary": "Reads fine.", "findings": []}\n' >"$prd/.tmp/prereview/1/$rname.json"
    printf 'REVIEWED\n' >"$prd/.tmp/prereview/1/$rname.status"
  done
  until_task D-2 "D-2 open_gate" '.phase == "open_gate"'
  # Pre-seed an existing open PR #88 on acme/reuse at head2 before authorizing Open PR!
  jq --arg b "$branch2" --arg h "$head2" '. + [{
    number: 88, repo: "acme/reuse", state: "open",
    url: "https://github.com/acme/reuse/pull/88", html_url: "https://github.com/acme/reuse/pull/88",
    title: "feat: return 1", body: "Pre-existing PR", draft: true,
    head: {ref: $b, sha: $h}, head_sha: $h, base: {ref: "main"}, user: {login: "you"}
  }]' "$g/gh/prs.json" >"$g/gh/prs.json.tmp" && mv "$g/gh/prs.json.tmp" "$g/gh/prs.json"
  answer_of D-2 "Open PR"
  until_task D-2 "D-2 reuses PR #88" '.state == "open" and .pr_number == 88'
  "$wh" effect ls --docket D-2 --json | jq -e 'any(.effects[]; .kind == "pr_create" and .state == "confirmed" and .receipt.number == 88 and .receipt.reused == true)' >/dev/null ||
    fail "D-2 pr_create did not record reused=true: $("$wh" effect ls --docket D-2 --json)"
  jq -se '[.[] | select(.kind == "pr" and .repo == "acme/reuse")] | length == 0' "$g/gh/writes.jsonl" >/dev/null ||
    fail "PR reuse wrote a duplicate PR for acme/reuse"
  ok "[A] T15 PR reuse confirmed: D-2 reused #88 (reused=true, 0 new PR writes)"

  # 8. Wait for D-1's pr_create to reconcile via E9 lookup after 120 s ABSENCE_AFTER_MS!
  step "[A] T15: wait for D-1 pr_create E9 lookup confirmation (real 120 s ABSENCE_AFTER_MS)"
  for _ in $(seq 280); do
    "$wh" effect show "$pr_eid" --json 2>/dev/null | jq -e '.state == "confirmed"' >/dev/null 2>&1 && break
    sleep 0.5
  done
  "$wh" effect show "$pr_eid" --json | jq -e '.state == "confirmed" and .receipt.number == 45 and .receipt.reused == false and any(.lookups[]; .found == "found")' >/dev/null ||
    fail "D-1 pr_create did not confirm via E9 lookup: $("$wh" effect show "$pr_eid" --json)"
  until_task D-1 "D-1 becomes open at #45" '.state == "open" and .pr_number == 45'
  "$wh" effect ls --docket D-1 --json | jq -e '
    ([.effects[] | select(.kind == "push" and .state == "confirmed")] | length) == 1 and
    ([.effects[] | select(.kind == "pr_create" and .state == "confirmed")] | length) == 1
  ' >/dev/null || fail "expected exactly 1 confirmed push and 1 confirmed pr_create on D-1: $("$wh" effect ls --docket D-1 --json)"
  jq -se '[.[] | select(.kind == "pr" and .repo == "acme/api")] | length == 1' "$g/gh/writes.jsonl" >/dev/null ||
    fail "publisher created a duplicate PR for acme/api"
  ok "[A] publisher.sent recovered via E9 lookup: D-1 open at #45, 1 confirmed push, 1 PR write, 0 duplicates"

  # 9. T15 Address round on same verified checkout lineage (mbp gen 2), first-person refusal, lease push, no merge.
  step "[A] T15: address round on same lineage (first-person refusal, lease push, replies, no merge)"
  local main1
  main1=$(git --git-dir="$origin_api" rev-parse main)
  jq -n --arg head "$head1" --arg boid "$main1" '{data: {
    viewer: {login: "you"},
    repository: {pullRequest: {
      number: 45, title: "feat(webhooks): retry 5xx deliveries", state: "OPEN", url: "https://github.com/acme/api/pull/45",
      headRefOid: $head, baseRefName: "main", baseRefOid: $boid, mergeable: "MERGEABLE", mergeStateStatus: "CLEAN",
      author: {login: "you"}, reviewRequests: {nodes: []},
      reviews: {nodes: [{"databaseId": 7, "url": "https://github.com/acme/api/pull/45#pullrequestreview-7", "state": "CHANGES_REQUESTED", "body": "Add retry cap test.", "submittedAt": "2026-12-16T10:01:00Z", "author": {"login": "dana", "__typename": "User"}}]},
      comments: {nodes: []},
      reviewThreads: {nodes: [{"isResolved": false, "isOutdated": false, "path": "deliver.ts", "line": 1, "comments": {"nodes": [{"databaseId": 100, "url": "https://github.com/acme/api/pull/45#discussion_r100", "body": "What caps retries?", "createdAt": "2026-12-16T10:00:00Z", "author": {"login": "dana", "__typename": "User"}}]}}]},
      commits: {nodes: [{commit: {oid: $head, statusCheckRollup: {state: "FAILURE", contexts: {nodes: [{"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "FAILURE", "detailsUrl": "https://github.com/acme/api/actions/runs/5/job/6"}]}}}}]}
    }}}}' >"$g/gh/pr-45.json"
  echo '[{"repo":"acme/api","pr":45,"id":100,"html_url":"https://github.com/acme/api/pull/45#discussion_r100","body":"What caps retries?","user":{"login":"dana"}}]' >"$g/gh/comments.json"
  echo "FAIL deliver.test.ts > caps retries at 3" >"$g/gh/job-6.log"

  until_task D-1 "feedback triggers address ask" '.asks | index("address")'
  answer_of D-1 "Address it"
  until_task D-1 "address round 1 starts" '.phase == "addressing" and .round.n == 1'
  local wt_addr
  wt_addr=$(m4_wait_role_cwd "$base" D-1 builder builder ".tmp/inputs/brief/address.md" "$g/rex-b.json")
  [ "$wt_addr" = "$wt_b" ] || fail "address round did not stay on the same verified checkout lineage ($wt_addr != $wt_b)"

  printf 'export function deliver() { /* retries 5xx up to 3 times; logs each try */ }\n' >"$wt_addr/deliver.ts"
  git -C "$wt_addr" add -A -- . ':!.tmp' && git -C "$wt_addr" commit --quiet -m "fix(webhooks): cap retries at 3"
  local sha_addr
  sha_addr=$(git -C "$wt_addr" rev-parse --short HEAD)
  mkdir -p "$wt_addr/.tmp/address/round-1"

  # First-person reply must be refused: wait for the refusal delivery to reach the builder pane (never SQLite).
  cat >"$wt_addr/.tmp/address/round-1/replies.json" <<EOF
{"replies": [{"comment_id": 100, "body": "I capped retries at three in $sha_addr."}],
 "answers": [{"url": "https://github.com/acme/api/pull/45#pullrequestreview-7", "label": "dana's review", "body": "Covered in $sha_addr."}],
 "rerequest": ["dana"]}
EOF
  say_in "$wt_addr" BUILT status.txt
  local fp_refused=0
  for _ in $(seq 60); do
    if { [ -f "$wt_addr/.tmp/inputs/context/feedback.md" ] && grep -q "first person" "$wt_addr/.tmp/inputs/context/feedback.md"; } \
      || jq -e 'any(.pasted[]?; .text | contains("first person"))' "$g/rex-b.json" >/dev/null 2>&1; then
      fp_refused=1
      break
    fi
    sleep 0.5
  done
  [ "$fp_refused" = 1 ] || fail "first-person reply was not sent back to builder pane: $(jq -c .pasted "$g/rex-b.json")"
  task_of D-1 | jq -e '.phase == "addressing"' >/dev/null || fail "first-person reply advanced phase out of addressing"
  ok "[A] first-person reply refused and sent back to builder"

  # Fixed third-person replies -> check -> push gate.
  cat >"$wt_addr/.tmp/address/round-1/replies.json" <<EOF
{"replies": [{"comment_id": 100, "body": "Fixed in $sha_addr. Retries stop at 3."}],
 "answers": [{"url": "https://github.com/acme/api/pull/45#pullrequestreview-7", "label": "dana's review", "body": "Test added in $sha_addr."}],
 "rerequest": ["dana"]}
EOF
  say_in "$wt_addr" BUILT status.txt
  until_task D-1 "address round checked" '.phase == "checking"'
  pass_checker D-1 "$wt_addr" "Retry cap verified."
  until_task D-1 "address round reaches push_gate" '.phase == "push_gate"'

  # Moved-head / branch-overwrite refusal (force-with-lease): move origin/$branch1 behind Build's back!
  local addr_push_v1 stray_head
  addr_push_v1=$("$wh" effect ls --docket D-1 --json | jq -r '.effects[] | select(.kind == "push" and .state == "proposed") | .effect')
  [ -n "$addr_push_v1" ] || fail "no proposed address push effect at push_gate"
  git clone --quiet -b "$branch1" "$origin_api" "$g/stray-push" 2>/dev/null
  (
    cd "$g/stray-push"
    git config user.email other@example.com; git config user.name Other
    printf '// concurrent commit on origin\n' >>deliver.ts
    git commit --quiet -am "chore: concurrent commit"
    git push --quiet origin "HEAD:refs/heads/$branch1"
  )
  stray_head=$(git --git-dir="$origin_api" rev-parse "$branch1")
  [ "$stray_head" != "$head1" ] || fail "stray commit did not advance origin/$branch1"
  answer_of D-1 "Push and reply"
  for _ in $(seq 60); do
    "$wh" effect show "$addr_push_v1" --json 2>/dev/null | jq -e '.state == "invalidated" and .reason == "branch_moved"' >/dev/null 2>&1 && break
    sleep 0.25
  done
  "$wh" effect show "$addr_push_v1" --json | jq -e '.state == "invalidated" and .reason == "branch_moved"' >/dev/null ||
    fail "moved-head push was not refused with branch_moved: $("$wh" effect show "$addr_push_v1" --json)"
  [ "$(git --git-dir="$origin_api" rev-parse "$branch1")" = "$stray_head" ] || fail "lease-refused push overwrote origin/$branch1"
  jq -se '[.[] | select(.kind == "reply" and .repo == "acme/api")] | length == 0' "$g/gh/writes.jsonl" >/dev/null ||
    fail "reply posted despite refused push"
  until_task D-1 "returns to push_gate after moved-head refusal" '.phase == "push_gate"'
  api "$base/api/dockets/D-1" | jq -e 'any(.entries[]; .data.what == "build-attention" and (.body | contains("moved on GitHub")))' >/dev/null ||
    fail "D-1 docket missing moved-branch build-attention entry: $(api "$base/api/dockets/D-1" | jq -c '[.entries[] | {kind, body, data}]')"
  ok "[A] moved-head push refused (invalidated: branch_moved), origin untouched (no branch overwrite), 0 replies posted"

  # Rewind origin/$branch1 back to head1, retry push effect via CLI, authorize v2 chain -> push & reply succeed!
  git --git-dir="$origin_api" update-ref "refs/heads/$branch1" "$head1"
  "$wh" effect retry "$addr_push_v1" --json >/dev/null || fail "wh effect retry on refused push failed"
  local addr_push_v2=""
  for _ in $(seq 60); do
    addr_push_v2=$("$wh" effect ls --docket D-1 --json 2>/dev/null | jq -r '.effects[] | select(.kind == "push" and .state == "proposed") | .effect' | head -1)
    [ -n "$addr_push_v2" ] && break
    sleep 0.25
  done
  [ -n "$addr_push_v2" ] || fail "retrying refused push did not propose v2 push: $("$wh" effect ls --docket D-1 --json)"
  "$wh" effect authorize "$addr_push_v2" --json >/dev/null || fail "authorizing v2 push chain failed"
  until_task D-1 "address round pushed" '.state == "open" and .round == null and .rounds == 1'
  for _ in $(seq 40); do
    "$wh" effect ls --docket D-1 --json | jq -e '[.effects[] | select(.kind == "reviewers_request" and .state == "confirmed")] | length >= 1' >/dev/null 2>&1 && break
    sleep 0.25
  done
  [ "$(git --git-dir="$origin_api" rev-parse "$branch1")" = "$(at "$wt_addr")" ] || fail "origin missing address commit"
  "$wh" effect ls --docket D-1 --json | jq -e '
    ([.effects[] | select(.kind == "push" and .state == "confirmed")] | length) == 2 and
    ([.effects[] | select(.kind == "push" and .state == "invalidated" and .reason == "branch_moved")] | length) == 1
  ' >/dev/null || fail "unexpected D-1 push effect counts: $("$wh" effect ls --docket D-1 --json)"
  jq -se --arg s "Fixed in $sha_addr. Retries stop at 3." '
    [.[] | select(.kind == "reply" and .repo == "acme/api")] as $rs |
    ($rs | length) == 1 and ($rs[0].body | contains($s)) and ($rs[0].body | contains("I capped") | not)
  ' "$g/gh/writes.jsonl" >/dev/null || fail "expected 1 third-person reply without first-person text: $(cat "$g/gh/writes.jsonl")"
  jq -se '[.[] | select(.kind == "comment" and .repo == "acme/api")] | length == 1' "$g/gh/writes.jsonl" >/dev/null || fail "expected 1 issue comment"
  jq -se '[.[] | select(.kind == "rerequest" and .repo == "acme/api")] | length == 1' "$g/gh/writes.jsonl" >/dev/null || fail "expected 1 rerequest"
  jq -se '[.[] | select(.kind == "merge")] | length == 0' "$g/gh/writes.jsonl" >/dev/null || fail "Wheelhouse must never merge"
  task_of D-1 | jq -e '.state == "open"' >/dev/null || fail "PR must stay open for human merge"
  "$wh" lineage show build:D-1 --json | jq -e --arg to "$mbp_id" '.state == "live" and .worker == $to and .generation == 2' >/dev/null ||
    fail "lineage changed unexpectedly during T15"
  feed_changes_since "$base" "$snap_a" | jq -e --arg e "$pr_eid" 'any(.changes[]; .subject.kind == "effect" and .subject.effect == $e)' >/dev/null ||
    fail "change feed missing confirmed pr_create effect $pr_eid"
  ok "[A] T13 + T15 passed completely (same lineage gen 2 on mbp, wall + lease refusal proven, 0 dupes, PR open for human, feed verified)"
}

# ==============================================================================
# GROUP B: T14 (blind review across two hosts) + results.admit kill point
# ==============================================================================
run_group_b() {
  local g="$t/b"
  local port_a=$((port0 + 2))
  local port_b=$((port0 + 3))
  local base="http://127.0.0.1:$port_a"
  local sock_a sock_b
  sock_a=$(mktemp -u /tmp/wh-eff-b0.XXXX).sock
  sock_b=$(mktemp -u /tmp/wh-eff-b1.XXXX).sock
  mkdir -p "$g/home" "$g/gh" "$g/fake-gh" "$g/state" "$g/b"
  printf '%s' "$sock_a" >"$g/sock-a"
  printf '%s' "$sock_b" >"$g/sock-b"

  fail() {
    printf '\n[Group B] FAIL: %s\n' "$*" >&2
    printf '\n[Group B] Review: %s\n' "$(api "$base/api/review" 2>/dev/null)" >&2
    printf '\n[Group B] Workers: %s\n' "$(api "$base/api/v1/workers" 2>/dev/null)" >&2
    printf '\n[Group B] Effects: %s\n' "$(api "$base/api/v1/effects" 2>/dev/null)" >&2
    printf '\n[Group B] Runs: %s\n' "$(api "$base/api/v1/runs?status=all" 2>/dev/null | jq -c '[.runs[] | {run, role, status, attempts: [.attempts[] | {attempt, worker, phase, end}]}]')" >&2
    for qid in $(api "$base/api/v1/runs?status=queued" 2>/dev/null | jq -r '.runs[].run' 2>/dev/null || true); do
      printf '\n[Group B] Why %s: %s\n' "$qid" "$(api "$base/api/v1/runs/$qid/placement" 2>/dev/null)" >&2
    done
    printf '\n[Group B] Studio-R log (tail -35):\n' >&2
    tail -35 "$g/hub-a.log" >&2 || true
    printf '\n[Group B] Worker mbp-r log (tail -25):\n' >&2
    tail -25 "$g/b/hub.log" >&2 || true
    exit 1
  }

  # Three repos: acme/api (ask, 2 blind reviewers), acme/rule (rule policy), acme/auto (auto policy).
  local origin_api="$g/origin/acme/api.git"
  local origin_rule="$g/origin/acme/rule.git"
  local origin_auto="$g/origin/acme/auto.git"
  git init --bare --quiet -b main "$origin_api"
  git init --bare --quiet -b main "$origin_rule"
  git init --bare --quiet -b main "$origin_auto"

  local auth_api="$g/author-api"
  git clone --quiet "$origin_api" "$auth_api" 2>/dev/null
  (
    cd "$auth_api"
    git config user.email dana@example.com; git config user.name Dana
    mkdir -p src auth docs
    printf 'pub fn retry() {}\n' >src/app.rs
    printf 'pub fn login() {}\n' >auth/login.rs
    printf '# API\n' >docs/README.md
    git add . && git commit --quiet -m "chore: start" && git push --quiet origin HEAD:main
    git checkout --quiet -b retries
    for i in $(seq 30); do printf 'pub fn backoff_%s() {}\n' "$i" >>src/app.rs; done
    git commit --quiet -am "feat: backoff"
    git push --quiet --force origin HEAD:refs/pull/45/head
  )
  local c1
  c1=$(git -C "$auth_api" rev-parse HEAD)

  # Seed acme/rule#46 and acme/auto#47.
  seed_small_pr() { # repo origin_dir author_dir pr_num branch title
    local repo=$1 odir=$2 adir=$3 num=$4 br=$5 title=$6
    git clone --quiet "$odir" "$adir" 2>/dev/null
    (
      cd "$adir"
      git config user.email dana@example.com; git config user.name Dana
      mkdir -p src
      printf 'pub fn base() {}\n' >src/lib.rs
      git add . && git commit --quiet -m "chore: seed" && git push --quiet origin HEAD:main
      git checkout --quiet -b "$br"
      printf 'pub fn helper() {}\n' >>src/lib.rs
      git commit --quiet -am "feat: helper"
      git push --quiet --force origin HEAD:refs/pull/"$num"/head
    )
    local sha
    sha=$(git -C "$adir" rev-parse HEAD)
    jq -nc --arg h "$sha" --arg t "$title" --arg b "$br" --arg r "$repo" --arg o "$odir" \
      '{head: $h, title: $t, branch: $b, author: "dana", repo: $r, origin: $o, files: [{path: "src/lib.rs"}], additions: 1}' >"$g/gh/pr-$num.meta.json"
    printf '%s' "$sha"
  }
  local c_rule c_auto
  c_rule=$(seed_small_pr "acme/rule" "$origin_rule" "$g/author-rule" 46 "feat-rule" "Rule policy PR")
  c_auto=$(seed_small_pr "acme/auto" "$origin_auto" "$g/author-auto" 47 "feat-auto" "Auto policy PR")

  update_api_pr() { # sha
    jq -nc --arg h "$1" --arg o "$origin_api" \
      '{head: $h, title: "Retry with backoff", branch: "retries", author: "dana", repo: "acme/api", origin: $o, files: [{path: "src/app.rs"}], additions: 30}' >"$g/gh/pr-45.meta.json"
    jq -nc --arg h1 "$1" --arg h2 "$c_rule" --arg h3 "$c_auto" '[
      {number: 45, repo: "acme/api", url: "https://github.com/acme/api/pull/45", html_url: "https://github.com/acme/api/pull/45", state: "open", title: "Retry with backoff", body: "", draft: false, head: {ref: "retries", sha: $h1}, head_sha: $h1, base: {ref: "main"}, user: {login: "dana"}},
      {number: 46, repo: "acme/rule", url: "https://github.com/acme/rule/pull/46", html_url: "https://github.com/acme/rule/pull/46", state: "open", title: "Rule policy PR", body: "", draft: false, head: {ref: "feat-rule", sha: $h2}, head_sha: $h2, base: {ref: "main"}, user: {login: "dana"}},
      {number: 47, repo: "acme/auto", url: "https://github.com/acme/auto/pull/47", html_url: "https://github.com/acme/auto/pull/47", state: "open", title: "Auto policy PR", body: "", draft: false, head: {ref: "feat-auto", sha: $h3}, head_sha: $h3, base: {ref: "main"}, user: {login: "dana"}}
    ]' >"$g/fake-gh/prs.json"
    jq -nc --arg h1 "$1" --arg h2 "$c_rule" --arg h3 "$c_auto" '{data: {viewer: {login: "you"}, search: {nodes: []},
      r1: {p45: {number: 45, title: "Retry with backoff", url: "https://github.com/acme/api/pull/45", state: "OPEN", isDraft: false, headRefOid: $h1, author: {login: "dana"}}},
      r2: {p46: {number: 46, title: "Rule policy PR", url: "https://github.com/acme/rule/pull/46", state: "OPEN", isDraft: false, headRefOid: $h2, author: {login: "dana"}}},
      r3: {p47: {number: 47, title: "Auto policy PR", url: "https://github.com/acme/auto/pull/47", state: "OPEN", isDraft: false, headRefOid: $h3, author: {login: "dana"}}}}}' >"$g/gh/viewer.json"
  }
  printf 'you\n' >"$g/fake-gh/login"
  # Pre-seed a markerless review by `you` on acme/api#45 to verify missing-marker lookup ignores it!
  printf '[{"repo":"acme/api","pr":45,"id":4999,"state":"COMMENTED","html_url":"https://github.com/acme/api/pull/45#pullrequestreview-4999","body":"Earlier manual note without any marker","user":{"login":"you"}}]' >"$g/fake-gh/reviews.json"
  printf '[{"id":9001,"repo":"acme/api","pr":45,"number":45,"user":{"login":"dana"},"body":"Does backoff cap?"}]' >"$g/fake-gh/comments.json"
  printf '[]' >"$g/fake-gh/issue_comments.json"
  update_api_pr "$c1"

  m4_write_review_gh "$g/gh/gh" "$here/fake-gh"
  git clone --quiet "$origin_api" "$g/checkout-api" 2>/dev/null
  git clone --quiet "$origin_rule" "$g/checkout-rule" 2>/dev/null
  git clone --quiet "$origin_auto" "$g/checkout-auto" 2>/dev/null

  cat >"$g/review.lua" <<EOF
return {
  repos = {
    ["acme/api"] = { checkout = "$g/checkout-api", post = "ask" },
    ["acme/rule"] = { checkout = "$g/checkout-rule", post = { auto = { verdict = "approve", max_lines = 100 } }, reviewers = { { name = "codex", agent = "codex" } } },
    ["acme/auto"] = { checkout = "$g/checkout-auto", post = "auto", reviewers = { { name = "codex", agent = "codex" } } },
  },
  reviewers = { { name = "codex", agent = "codex" }, { name = "codex-2", agent = "codex" } },
  checker = "codex",
  post = "ask",
  guides = { review = "Review it.", merge_risk = false },
  on_push = function(pr)
    if pr.push_touches("auth/") then return "reviewers" end
    return pr.push_lines < 20 and "checker" or "reviewers"
  end,
}
EOF

  jq -nc --arg home "$g/home" '{sessions: [], home: $home, host_id: "host-b-studio", instance_id: "rex-boot-1"}' >"$g/rex-a.json"
  jq -nc '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0}' >"$g/hc.json"
  # 1 slot on studior + 4 slots on mbpr forces the 2 blind reviewers onto 2 separate hosts (asserted via w1 != w2)!
  echo '{"fleet": {"node": "studior", "prefix": "D"}, "execution": {"slots": 1}}' >"$g/settings-a.json"

  export HOME="$g/home" USER=you WH_STATE="$g/state" WH_SOCKET="$sock_a" WH_HTTP="127.0.0.1:$port_a" \
    WH_SETTINGS="$g/settings-a.json" WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_RUNTIME=rex \
    WH_REX="$here/fake-rex" WH_WORLD="$g/rex-a.json" WH_HC="$here/fake-hc" WH_HC_WORLD="$g/hc.json" \
    WH_HERDR_APP=/usr/bin/true WH_GH="$g/gh/gh" WH_FAKE_GH="$g/fake-gh" WH_GH_DIR="$g/gh" \
    ORIGIN="$origin_api" WH_GIT_BASE="$g/origin" WH_REVIEW_CONFIG="$g/review.lua" WH_REVIEW_DATA="$g/review" \
    WH_REVIEW_SETTLE=2 WH_BUILD_CONFIG="$g/none.lua" WH_BUILD_DATA="$g/build" WH_LOOP_STEP_MS=250

  start_studio() { # [WH_FAULT]
    local flt=${1:-}
    WH_FAULT="$flt" "$wh" serve >>"$g/hub-a.log" 2>&1 &
    printf '%s' "$!" >"$g/pid-a"
    m4_wait_hub "$base" 60 || fail "studio-r didn't start (WH_FAULT=${flt:-none})"
    local lbl
    lbl=$(m4_wait_embedded_worker "$base" 60) || fail "studio-r embedded worker didn't become active"
    "$wh" workers grant "$lbl" --projects '*' --json >/dev/null || true
  }
  stop_studio() {
    m4_stop_pid "$(cat "$g/pid-a" 2>/dev/null || true)"
    rm -f "$g/pid-a"
  }
  pr_of() { api "$base/api/review" | jq -c --arg k "$1" '.prs[] | select(.full_key == $k)'; }
  until_pr() { # key what jq-filter
    for _ in $(seq 120); do
      pr_of "$1" | jq -e "$3" >/dev/null 2>&1 && return 0
      sleep 0.5
    done
    fail "$1: $2"
  }
  ws_of_run() { # run_id: locate workspace on studio-r or mbp-r (poll until visible)
    local rid=$1 bid cwd="" wf p1="$g/state/worker/ws/$1.1" p2="$g/b/state/worker/ws/$1.1"
    for _ in $(seq 40); do
      if [ -d "$p1" ]; then printf '%s' "$p1"; return 0; fi
      if [ -d "$p2" ]; then printf '%s' "$p2"; return 0; fi
      bid=$(api "$base/api/v1/runs/$rid" 2>/dev/null | jq -r '.attempts[-1].binding.block // empty' 2>/dev/null || true)
      if [ -n "$bid" ]; then
        for wf in "$g/rex-a.json" "$g/rex-b.json"; do
          [ -f "$wf" ] || continue
          cwd=$(jq -r --arg b "$bid" '.sessions[].windows[].blocks[] | select(.block_id == $b) | .cwd // empty' "$wf" 2>/dev/null || true)
          if [ -n "$cwd" ] && [ -d "$cwd" ]; then printf '%s' "$cwd"; return 0; fi
        done
      fi
      sleep 0.25
    done
    fail "workspace not found for run $rid"
  }

  # 1. Start studio-r (slots=1) + mbp-r (slots=4) and start blind review across both hosts.
  step "[B] T14: blind review across two hosts (studio-r slots=1 + mbp-r slots=4)"
  start_studio ""
  m4_start_enrolled_worker "$wh" "$base" mbpr "$g/b" "$port_b" "$sock_b" "$g/rex-b.json" "$g/home" \
    "reviewer,checker,builder,agent" '*' "$g/pid-b" "$g/wid-b" "$g/none.lua" 4
  "$wh" review on >/dev/null
  "$wh" review resume >/dev/null
  "$wh" review pickup acme/api 45 >/dev/null
  until_pr "acme/api#45" "round 1 starts on v2" '.state == "reviewing" and .phase == "reviewer" and .round == 1 and .engine == "v2" and (.reviewers | length) == 2'
  local run1 run2 w1 w2 ws1 ws2
  run1=$(pr_of "acme/api#45" | jq -r '.reviewers[] | select(.name == "codex") | .run')
  run2=$(pr_of "acme/api#45" | jq -r '.reviewers[] | select(.name == "codex-2") | .run')
  m4_wait_run "$base" "codex reaches running" "$run1" '.status == "running"'
  m4_wait_run "$base" "codex-2 reaches running" "$run2" '.status == "running"'
  w1=$(api "$base/api/v1/runs/$run1" | jq -r '.attempts[-1].worker')
  w2=$(api "$base/api/v1/runs/$run2" | jq -r '.attempts[-1].worker')
  [ -n "$w1" ] && [ -n "$w2" ] && [ "$w1" != "$w2" ] || fail "blind reviewers did not spread across two hosts (w1=$w1, w2=$w2)"
  ws1=$(ws_of_run "$run1")
  ws2=$(ws_of_run "$run2")
  [ -f "$ws1/.tmp/inputs/brief/codex.md" ] && [ ! -f "$ws1/.tmp/inputs/brief/codex-2.md" ] || fail "codex workspace leaks codex-2 brief"
  [ -f "$ws2/.tmp/inputs/brief/codex-2.md" ] && [ ! -f "$ws2/.tmp/inputs/brief/codex.md" ] || fail "codex-2 workspace leaks codex brief"
  [ ! -d "$ws1/.tmp/inputs/draft" ] && [ ! -d "$ws2/.tmp/inputs/draft" ] || fail "blind reviewer has peer drafts"
  ok "[B] blind reviewers running across two hosts (w1=$w1, w2=$w2) with independent contexts"

  # 2. Mid-round push to auth/: Command::Refresh across both hosts + stale READY_TO_POST ignored.
  step "[B] T14: changed head -> Refresh on both hosts + stale draft rejected"
  printf 'pub fn login() { check_lockout(); }\n' >"$auth_api/auth/login.rs"
  git -C "$auth_api" commit --quiet -am "fix: lock out after five tries"
  git -C "$auth_api" push --quiet --force origin HEAD:refs/pull/45/head
  local c2
  c2=$(git -C "$auth_api" rev-parse HEAD)
  update_api_pr "$c2"
  "$wh" review check >/dev/null
  for ws in "$ws1" "$ws2"; do
    for _ in $(seq 40); do
      [ "$(git -C "$ws" rev-parse --verify --quiet refs/wh/round-head 2>/dev/null || true)" = "$c2" ] && break
      sleep 0.5
    done
    [ "$(git -C "$ws" rev-parse refs/wh/round-head)" = "$c2" ] || fail "refs/wh/round-head not refreshed to $(s7 "$c2") in $ws"
    [ "$(at "$ws")" = "$c1" ] || fail "Refresh moved HEAD under running reviewer"
  done
  # Stale READY_TO_POST (missing c2) in BOTH workspaces must be ignored (neither admitted nor advancing phase).
  for ws in "$ws1" "$ws2"; do
    mkdir -p "$ws/.tmp/rounds/1"
    printf '{"event":"APPROVE","verdict":"Stale.","findings":[]}\n' >"$ws/.tmp/rounds/1/review.json"
    printf '# Stale draft\n' >"$ws/.tmp/rounds/1/report.md"
    printf 'READY_TO_POST\n' >"$ws/.tmp/status.txt"
  done
  sleep 2
  pr_of "acme/api#45" | jq -e '.phase == "reviewer"' >/dev/null || fail "stale READY_TO_POST advanced round"
  api "$base/api/v1/runs/$run1" | jq -e '[.results[]? | select(.name == "draft")] | length == 0' >/dev/null ||
    fail "stale READY_TO_POST admitted a draft on codex: $(api "$base/api/v1/runs/$run1")"
  api "$base/api/v1/runs/$run2" | jq -e '[.results[]? | select(.name == "draft")] | length == 0' >/dev/null ||
    fail "stale READY_TO_POST admitted a draft on codex-2: $(api "$base/api/v1/runs/$run2")"
  ok "[B] both hosts refreshed to $(s7 "$c2"); stale drafts in both workspaces rejected (0 admitted)"

  # 3. Kill point results.admit: abort studio-r before committing exec_results, then recover cleanly!
  step "[B] T14 + kill point results.admit: admit codex draft across crash + partial draft check-now"
  stop_studio
  start_studio "results.admit"
  printf '{"event":"APPROVE","verdict":"Fresh codex draft at %s.","findings":[]}\n' "$(s7 "$c2")" >"$ws1/.tmp/rounds/1/review.json"
  printf '# Fresh codex draft\n' >"$ws1/.tmp/rounds/1/report.md"
  printf 'READY_TO_POST %s\n' "$(s7 "$c2")" >"$ws1/.tmp/status.txt"
  m4_wait_fault "$(cat "$g/pid-a")" "results.admit" "$g/hub-a.log" 60 || fail "studio-r did not abort at results.admit"
  rm -f "$g/pid-a"
  ok "[B] studio-r aborted at results.admit (SIGABRT + fault log) before exec_results commit"

  # Restart studio-r unarmed -> worker resends ResultReady -> admitted once!
  start_studio ""
  for _ in $(seq 60); do
    api "$base/api/v1/runs/$run1" 2>/dev/null | jq -e '[.results[]? | select(.name == "draft")] | length == 1' >/dev/null 2>&1 && break
    sleep 0.5
  done
  api "$base/api/v1/runs/$run1" | jq -e '[.results[]? | select(.name == "draft")] | length == 1' >/dev/null ||
    fail "results.admit recovery did not admit codex draft once: $(api "$base/api/v1/runs/$run1")"
  # Partial draft: cancel codex-2 without a draft -> pane-closed attention -> retry only codex-2 (keeping codex untouched) -> both drafts -> checker!
  "$wh" run cancel "$run2" --reason "simulate partial draft" --json >/dev/null || fail "canceling codex-2"
  m4_wait_run "$base" "codex-2 ends" "$run2" '.status == "ended"'
  until_pr "acme/api#45" "partial draft raises attention" '.attention != null and .attention.kind == "pane-closed" and (.attention.text | contains("codex-2"))'
  api -X POST "$base/api/review/retry" -d '{"key": "acme/api#45", "reviewer": "codex-2"}' >/dev/null
  local run2_retry ws2_retry
  for _ in $(seq 40); do
    run2_retry=$(pr_of "acme/api#45" | jq -r '.reviewers[] | select(.name == "codex-2") | .run // empty')
    [ -n "$run2_retry" ] && [ "$run2_retry" != "$run2" ] && break
    sleep 0.25
  done
  [ -n "$run2_retry" ] && [ "$run2_retry" != "$run2" ] || fail "retry did not replace codex-2 run"
  [ "$(pr_of "acme/api#45" | jq -r '.reviewers[] | select(.name == "codex") | .run')" = "$run1" ] || fail "retry disturbed codex's admitted run"
  m4_wait_run "$base" "retried codex-2 running" "$run2_retry" '.status == "running"'
  ws2_retry=$(ws_of_run "$run2_retry")
  mkdir -p "$ws2_retry/.tmp/rounds/1"
  printf '{"event":"APPROVE","verdict":"Retried codex-2 draft at %s.","findings":[]}\n' "$(s7 "$c2")" >"$ws2_retry/.tmp/rounds/1/review.json"
  printf '# Retried codex-2 draft\n' >"$ws2_retry/.tmp/rounds/1/report.md"
  printf 'READY_TO_POST %s\n' "$(s7 "$c2")" >"$ws2_retry/.tmp/status.txt"
  until_pr "acme/api#45" "checker starts after retried codex-2 draft" '.phase == "checking" and .checker_run != null'
  local chk1 ws_chk1
  chk1=$(pr_of "acme/api#45" | jq -r '.checker_run')
  m4_wait_run "$base" "checker $chk1 running" "$chk1" '.status == "running"'
  ws_chk1=$(ws_of_run "$chk1")
  [ -f "$ws_chk1/.tmp/inputs/draft/codex-review.json" ] && [ -f "$ws_chk1/.tmp/inputs/draft/codex-2-review.json" ] ||
    fail "checker missing both admitted drafts in $ws_chk1"
  grep -qF "Fresh codex draft at $(s7 "$c2")" "$ws_chk1/.tmp/inputs/draft/codex-review.json" ||
    fail "checker codex draft does not contain fresh c2 text: $(cat "$ws_chk1/.tmp/inputs/draft/codex-review.json")"
  ! grep -q "Stale" "$ws_chk1/.tmp/inputs/draft/codex-review.json" || fail "stale codex draft leaked into checker"
  grep -qF "Retried codex-2 draft at $(s7 "$c2")" "$ws_chk1/.tmp/inputs/draft/codex-2-review.json" ||
    fail "checker codex-2 draft does not contain fresh c2 text: $(cat "$ws_chk1/.tmp/inputs/draft/codex-2-review.json")"
  ! grep -q "Stale" "$ws_chk1/.tmp/inputs/draft/codex-2-review.json" || fail "stale codex-2 draft leaked into checker"
  mkdir -p "$ws_chk1/.tmp/rounds/1"
  cat >"$ws_chk1/.tmp/rounds/1/review.verified.json" <<'JSON'
{"event":"APPROVE","verdict":"Checked at c2.","implementation":"Backoff added.","findings":[],"replies":[{"comment_id":9001,"body":"Confirmed backoff caps cleanly."}]}
JSON
  printf 'AWAITING_APPROVAL\n' >"$ws_chk1/.tmp/status.txt"
  until_pr "acme/api#45" "enters awaiting at c2" '.phase == "awaiting"'
  ok "[B] results.admit recovered once; partial draft attention + targeted retry of codex-2 ran checker cleanly"

  # 4. Checker-only refresh on small push.
  step "[B] T14: checker-only refresh on small non-auth push"
  printf '// retries are capped\n' >>"$auth_api/src/app.rs"
  git -C "$auth_api" commit --quiet -am "docs: note cap"
  git -C "$auth_api" push --quiet --force origin HEAD:refs/pull/45/head
  local c3
  c3=$(git -C "$auth_api" rev-parse HEAD)
  update_api_pr "$c3"
  "$wh" review check >/dev/null
  until_pr "acme/api#45" "checker-only refresh supersedes checker" '.phase == "checking" and .round_head == "'"$c3"'" and .checker_run != "'"$chk1"'"'
  local chk2 ws_chk2
  chk2=$(pr_of "acme/api#45" | jq -r '.checker_run')
  m4_wait_run "$base" "checker $chk2 running" "$chk2" '.status == "running"'
  ws_chk2=$(ws_of_run "$chk2")
  [ -f "$ws_chk2/.tmp/inputs/context/push-$(s7 "$c2").diff" ] && [ -f "$ws_chk2/.tmp/inputs/draft/review.verified-$(s7 "$c2").json" ] ||
    fail "checker-only refresh missing push diff or prior verified draft"
  [ "$(pr_of "acme/api#45" | jq -r '.reviewers[] | select(.name == "codex") | .run')" = "$run1" ] || fail "reviewers were restarted on small push"
  mkdir -p "$ws_chk2/.tmp/rounds/1"
  cat >"$ws_chk2/.tmp/rounds/1/review.verified.json" <<'JSON'
{"event":"APPROVE","verdict":"Looks right at c3.","implementation":"Backoff added.","findings":[],"replies":[{"comment_id":9001,"body":"Confirmed backoff caps cleanly."}]}
JSON
  printf 'AWAITING_APPROVAL\n' >"$ws_chk2/.tmp/status.txt"
  until_pr "acme/api#45" "awaiting at c3 under ask policy" '.phase == "awaiting" and .round_head == "'"$c3"'"'
  [ ! -f "$g/fake-gh/writes.jsonl" ] || fail "ask policy wrote before owner authorization"
  ok "[B] checker-only refresh succeeded; ask policy holds with 0 writes"

  # 5. Missing-marker lookup + drop-after-write (once) on acme/api#45 post!
  step "[B] T14: missing-marker lookup ignores markerless review + drop-after-write -> unknown"
  "$wh" review preview acme/api 45 --json >/dev/null || fail "review preview failed"
  printf 'once\n' >"$g/fake-gh/drop-after-write"
  local post_out rev_eid
  post_out=$("$wh" review post acme/api 45 --json) || fail "review post failed: $post_out"
  rev_eid=$(jq -r '.effect // empty' <<<"$post_out")
  [ -n "$rev_eid" ] || fail "review post returned no effect id: $post_out"
  for _ in $(seq 60); do
    "$wh" effect show "$rev_eid" --json 2>/dev/null | jq -e '.state == "unknown" and .reason == "lookup_needed"' >/dev/null 2>&1 && break
    sleep 0.25
  done
  "$wh" effect show "$rev_eid" --json | jq -e '.state == "unknown" and .reason == "lookup_needed"' >/dev/null ||
    fail "review_post did not enter unknown after drop-after-write: $("$wh" effect show "$rev_eid" --json)"
  local drop_ts
  drop_ts=$(python3 -c 'import time; print(int(time.time()))')
  jq -se '[.[] | select(.kind == "review" and .pr == 45)] | length == 1' "$g/fake-gh/writes.jsonl" >/dev/null ||
    fail "markerless review wrongly suppressed real review write"
  m4_wait_run "$base" "checker $chk2 ends before starting #46" "$chk2" '.status == "ended"'
  ok "[B] preflight ignored markerless review #4999; drop-after-write moved $rev_eid to unknown"

  # 6. During #45's 120 s window, verify post = rule (acme/rule#46) and post = auto (acme/auto#47)!
  step "[B] T14: post = rule (acme/rule#46) and post = auto (acme/auto#47) during 120 s window"
  finish_both_reviewers() { # key sha verdict
    local key=$1 sha=$2 verdict=$3 rn rid rws
    for rn in codex codex-2; do
      rid=$(pr_of "$key" | jq -r --arg n "$rn" '.reviewers[] | select(.name == $n) | .run')
      m4_wait_run "$base" "$key $rn running" "$rid" '.status == "running"'
      rws=$(ws_of_run "$rid")
      mkdir -p "$rws/.tmp/rounds/1"
      printf '{"event":"%s","verdict":"Draft.","findings":[]}\n' "$verdict" >"$rws/.tmp/rounds/1/review.json"
      printf '# Draft\n' >"$rws/.tmp/rounds/1/report.md"
      printf 'READY_TO_POST %s\n' "$(s7 "$sha")" >"$rws/.tmp/status.txt"
    done
  }
  "$wh" review pickup acme/rule 46 >/dev/null
  until_pr "acme/rule#46" "rule PR starts" '.phase == "reviewer" and .engine == "v2"'
  finish_both_reviewers "acme/rule#46" "$c_rule" "REQUEST_CHANGES"
  until_pr "acme/rule#46" "rule checker starts" '.phase == "checking" and .checker_run != null'
  local chk46 ws_chk46
  chk46=$(pr_of "acme/rule#46" | jq -r '.checker_run')
  m4_wait_run "$base" "rule checker running" "$chk46" '.status == "running"'
  ws_chk46=$(ws_of_run "$chk46")
  mkdir -p "$ws_chk46/.tmp/rounds/1"
  # First: REQUEST_CHANGES -> rule declines, stays awaiting!
  cat >"$ws_chk46/.tmp/rounds/1/review.verified.json" <<'JSON'
{"event":"REQUEST_CHANGES","verdict":"Needs change.","implementation":"Adds helper.","findings":[{"severity":"blocking","bullet":"check"}]}
JSON
  printf 'AWAITING_APPROVAL\n' >"$ws_chk46/.tmp/status.txt"
  until_pr "acme/rule#46" "rule declines REQUEST_CHANGES and waits" '.phase == "awaiting" and .post_decision.auto == false'
  jq -se '[.[] | select(.kind == "review" and .pr == 46)] | length == 0' "$g/fake-gh/writes.jsonl" >/dev/null ||
    fail "rule policy posted REQUEST_CHANGES when rule requires APPROVE"
  # Push a small fix to #46 -> checker-only refresh -> APPROVE -> rule matches and auto-posts with basis.kind=rule!
  printf '// fixed\n' >>"$g/author-rule/src/lib.rs"
  git -C "$g/author-rule" commit --quiet -am "fix: address check"
  git -C "$g/author-rule" push --quiet --force origin HEAD:refs/pull/46/head
  c_rule=$(git -C "$g/author-rule" rev-parse HEAD)
  jq -nc --arg h "$c_rule" --arg o "$origin_rule" \
    '{head: $h, title: "Rule policy PR", branch: "feat-rule", author: "dana", repo: "acme/rule", origin: $o, files: [{path: "src/lib.rs"}], additions: 2}' >"$g/gh/pr-46.meta.json"
  update_api_pr "$c3"
  "$wh" review check >/dev/null
  until_pr "acme/rule#46" "rule checker refreshes on fix" '.phase == "checking" and .checker_run != "'"$chk46"'"'
  local chk46b ws_chk46b
  chk46b=$(pr_of "acme/rule#46" | jq -r '.checker_run')
  m4_wait_run "$base" "rule checker 2 running" "$chk46b" '.status == "running"'
  ws_chk46b=$(ws_of_run "$chk46b")
  mkdir -p "$ws_chk46b/.tmp/rounds/1"
  cat >"$ws_chk46b/.tmp/rounds/1/review.verified.json" <<'JSON'
{"event":"APPROVE","verdict":"Fixed, LGTM.","implementation":"Adds helper.","findings":[]}
JSON
  printf 'AWAITING_APPROVAL\n' >"$ws_chk46b/.tmp/status.txt"
  until_pr "acme/rule#46" "rule approves and auto-posts #46" '.state == "posted"'
  "$wh" effect ls --json | jq -e 'any(.effects[]; .target == "acme/rule#46" and .state == "confirmed" and .basis.kind == "rule")' >/dev/null ||
    fail "rule policy did not confirm #46 with basis.kind=rule: $("$wh" effect ls --json)"
  m4_wait_run "$base" "rule checker $chk46b ends before starting #47" "$chk46b" '.status == "ended"'
  ok "[B] post=rule declined REQUEST_CHANGES then auto-posted APPROVE on #46 with basis.kind=rule"

  # Auto policy on acme/auto#47 -> authorizes automatically with BasisKind::Policy and posts!
  "$wh" review pickup acme/auto 47 >/dev/null
  until_pr "acme/auto#47" "auto PR starts" '.phase == "reviewer" and .engine == "v2"'
  finish_both_reviewers "acme/auto#47" "$c_auto" "APPROVE"
  until_pr "acme/auto#47" "auto checker starts" '.phase == "checking" and .checker_run != null'
  local chk47 ws_chk47
  chk47=$(pr_of "acme/auto#47" | jq -r '.checker_run')
  m4_wait_run "$base" "auto checker running" "$chk47" '.status == "running"'
  ws_chk47=$(ws_of_run "$chk47")
  mkdir -p "$ws_chk47/.tmp/rounds/1"
  cat >"$ws_chk47/.tmp/rounds/1/review.verified.json" <<'JSON'
{"event":"APPROVE","verdict":"LGTM.","implementation":"Adds helper.","findings":[]}
JSON
  printf 'AWAITING_APPROVAL\n' >"$ws_chk47/.tmp/status.txt"
  until_pr "acme/auto#47" "auto policy posts #47" '.state == "posted"'
  "$wh" effect ls --json | jq -e 'any(.effects[]; .target == "acme/auto#47" and .state == "confirmed" and .basis.kind == "policy")' >/dev/null ||
    fail "auto policy did not confirm with basis.kind=policy: $("$wh" effect ls --json)"
  ok "[B] post=auto confirmed #47 automatically with basis.kind=policy"

  # 7. Arm list-5xx before #45's 120 s lookup fires: verify failed lookup is NEVER absence, then clear & lookup -> E9!
  step "[B] T14: list-5xx lookup failure (never absence) -> wh effect lookup -> E9 confirmed (0 dupes)"
  touch "$g/fake-gh/list-5xx"
  for _ in $(seq 280); do
    "$wh" effect show "$rev_eid" --json 2>/dev/null | jq -e 'any(.lookups[]; .found == "failed")' >/dev/null 2>&1 && break
    sleep 0.5
  done
  "$wh" effect show "$rev_eid" --json | jq -e '.state == "unknown" and any(.lookups[]; .found == "failed")' >/dev/null ||
    fail "list-5xx lookup failure was not recorded on $rev_eid: $("$wh" effect show "$rev_eid" --json)"
  jq -se '[.[] | select(.kind == "review" and .pr == 45)] | length == 1' "$g/fake-gh/writes.jsonl" >/dev/null ||
    fail "list-5xx caused duplicate review write"

  # Clear list-5xx and trigger immediate lookup via CLI `wh effect lookup`.
  rm -f "$g/fake-gh/list-5xx"
  "$wh" effect lookup "$rev_eid" --json >/dev/null || fail "wh effect lookup failed"
  until_pr "acme/api#45" "E9 confirms #45 and posts chained reply" '.state == "posted"'
  for _ in $(seq 40); do
    jq -se '[.[] | select(.kind == "reply" and .pr == 45)] | length == 1' "$g/fake-gh/writes.jsonl" >/dev/null 2>&1 && break
    sleep 0.25
  done
  "$wh" effect show "$rev_eid" --json | jq -e '.state == "confirmed" and any(.lookups[]; .found == "found")' >/dev/null ||
    fail "review_post did not confirm via E9 lookup: $("$wh" effect show "$rev_eid" --json)"
  jq -se '
    [.[] | select(.kind == "review" and .pr == 45)] as $revs |
    ($revs | length) == 1 and ($revs[0].body | contains("Looks right at c3.")) and ($revs[0].body | contains("Stale") | not)
  ' "$g/fake-gh/writes.jsonl" >/dev/null ||
    fail "expected exactly 1 fresh review posted on #45 without Stale text: $(cat "$g/fake-gh/writes.jsonl")"
  jq -se '[.[] | select(.kind == "reply" and .pr == 45)] | length == 1' "$g/fake-gh/writes.jsonl" >/dev/null ||
    fail "expected exactly 1 reply on #45"
  local elapsed=$(( $(python3 -c 'import time; print(int(time.time()))') - drop_ts ))
  ok "[B] T14 passed completely (2-host blind, results.admit, partial draft, refresh, ask/rule/auto, missing-marker, list-5xx, drop-after-write E9 in ${elapsed}s, 0 dupes)"
}

# ==============================================================================
# GROUP C1: T20 provider half (restart + `wh store restore` rollback)
# ==============================================================================
run_group_c1() {
  local g="$t/c1"
  local port_c=$((port0 + 4))
  local base="http://127.0.0.1:$port_c"
  local sock_c
  sock_c=$(mktemp -u /tmp/wh-eff-c1.XXXX).sock
  mkdir -p "$g/home" "$g/gh" "$g/state" "$g/checkout"
  printf '%s' "$sock_c" >"$g/sock"
  echo you >"$g/gh/login"

  fail() {
    printf '\n[Group C1 T20] FAIL: %s\n' "$*" >&2
    printf '\n[Group C1 T20] Effects: %s\n' "$(api "$base/api/v1/effects" 2>/dev/null)" >&2
    printf '\n[Group C1 T20] Hub log (tail -35):\n' >&2
    tail -35 "$g/hub.log" >&2 || true
    exit 1
  }

  local origin_api="$g/origin/acme/api.git"
  local origin_web="$g/origin/acme/web.git"
  git init --bare --quiet -b main "$origin_api"
  git init --bare --quiet -b main "$origin_web"
  for pair in "api:$origin_api" "web:$origin_web"; do
    local name="${pair%%:*}" odir="${pair#*:}"
    git clone --quiet "$odir" "$g/checkout/$name" 2>/dev/null
    (
      cd "$g/checkout/$name"
      git config user.email you@example.com; git config user.name You
      printf 'export const v = 1;\n' >index.ts
      git add . && git commit --quiet -m "chore: seed $name" && git push --quiet origin HEAD:main
    )
  done

  jq -nc --arg home "$g/home" '{sessions: [], home: $home, host_id: "host-c1", instance_id: "rex-boot-1"}' >"$g/rex.json"
  jq -nc '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0}' >"$g/hc.json"
  echo '{"fleet": {"node": "studiot20", "prefix": "D"}}' >"$g/settings.json"
  cat >"$g/build.lua" <<EOF
return {
  repos = {
    ["acme/api"] = { checkout = "$g/checkout/api", checks = { test = "true" } },
    ["acme/web"] = { checkout = "$g/checkout/web", checks = { test = "true" } },
  },
  gates = { plan = "auto", push = "ask" },
  prereview = { reviewers = {} },
  pr = { draft = true, reviewers = { "dana" } },
}
EOF

  export HOME="$g/home" USER=you WH_STATE="$g/state" WH_SOCKET="$sock_c" WH_HTTP="127.0.0.1:$port_c" \
    WH_SETTINGS="$g/settings.json" WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_RUNTIME=rex \
    WH_REX="$here/fake-rex" WH_WORLD="$g/rex.json" WH_HC="$here/fake-hc" WH_HC_WORLD="$g/hc.json" \
    WH_HERDR_APP=/usr/bin/true WH_GH="$here/fake-gh" WH_FAKE_GH="$g/gh" WH_GIT_BASE="$g/origin" \
    WH_BUILD_CONFIG="$g/build.lua" WH_REVIEW_CONFIG="$g/none.lua" WH_BUILD_DATA="$g/build" \
    WH_BUILD_POLL_SECONDS=2 WH_LOOP_STEP_MS=250

  start_c1() { # [WH_FAULT]
    WH_FAULT="${1:-}" "$wh" serve >>"$g/hub.log" 2>&1 &
    printf '%s' "$!" >"$g/pid"
    m4_wait_hub "$base" 60 || fail "t20 hub didn't start"
    m4_wait_embedded_worker "$base" 60 >/dev/null || fail "t20 embedded worker didn't become active"
  }
  stop_c1() {
    m4_stop_pid "$(cat "$g/pid" 2>/dev/null || true)"
    rm -f "$g/pid"
  }
  build_to_open_gate() { # docket repo title
    local dk=$1 repo=$2 title=$3 wt cwt n
    api -X POST "$base/api/dockets" -d "$(jq -nc --arg t "$title" '{title: $t}')" >/dev/null
    api -X POST "$base/api/dockets/$dk/intent" -d '{"body": "Ship it.\n\n## Acceptance\n- [ ] Works"}' >/dev/null
    api -X POST "$base/api/build/start" -d "$(jq -nc --arg d "$dk" --arg r "$repo" '{from: $d, repo: $r}')" >/dev/null
    for _ in $(seq 80); do api "$base/api/build" | jq -e --arg d "$dk" '.tasks[] | select(.docket == $d and .phase == "planning")' >/dev/null 2>&1 && break; sleep 0.25; done
    wt=$(m4_wait_role_cwd "$base" "$dk" builder builder ".tmp/inputs/brief/plan.md" "$g/rex.json")
    write_valid_plan "$wt" "Ship $dk."
    say_in "$wt" PLAN_READY status.txt
    for _ in $(seq 80); do api "$base/api/build" | jq -e --arg d "$dk" '.tasks[] | select(.docket == $d and .phase == "building")' >/dev/null 2>&1 && break; sleep 0.25; done
    api "$base/api/build" | jq -e --arg d "$dk" '.tasks[] | select(.docket == $d and .phase == "building")' >/dev/null || fail "$dk did not advance to building"
    wt=$(m4_wait_role_cwd "$base" "$dk" builder builder ".tmp/inputs/brief/build.md" "$g/rex.json")
    printf 'export const v = 2; // %s\n' "$dk" >"$wt/index.ts"
    git -C "$wt" add -A -- . ':!.tmp' && git -C "$wt" commit --quiet -m "feat: $dk"
    printf '{"title": "feat: %s", "body": "Body for %s.", "draft": true}\n' "$dk" "$dk" >"$wt/.tmp/pr.json"
    say_in "$wt" BUILT status.txt
    for _ in $(seq 80); do api "$base/api/build" | jq -e --arg d "$dk" '.tasks[] | select(.docket == $d and .phase == "checking")' >/dev/null 2>&1 && break; sleep 0.25; done
    n=$(api "$base/api/build" | jq -r --arg d "$dk" '.tasks[] | select(.docket == $d) | .check_n')
    cwt=$(m4_wait_role_cwd "$base" "$dk" checker checker ".tmp/inputs/brief/check.md" "$g/rex.json")
    mkdir -p "$cwt/.tmp/check"
    jq -nc '{verdict: "pass", summary: "ok", findings: []}' >"$cwt/.tmp/check/check-$n.json"
    say_in "$cwt" CHECKED checker-status.txt
    for _ in $(seq 80); do api "$base/api/build" | jq -e --arg d "$dk" '.tasks[] | select(.docket == $d and .phase == "open_gate")' >/dev/null 2>&1 && break; sleep 0.25; done
    api "$base/api/build" | jq -e --arg d "$dk" '.tasks[] | select(.docket == $d and .phase == "open_gate")' >/dev/null || fail "$dk did not reach open_gate"
  }

  step "[C1] T20: prepare authorized chain (D-1) + proposed chain (D-2) and snapshot backup"
  start_c1 ""
  build_to_open_gate D-1 "acme/api" "T20 authorized chain"
  build_to_open_gate D-2 "acme/web" "T20 stays proposed"

  # Hold publisher, authorize D-1 (3-effect chain), leave D-2 Proposed!
  api -X POST "$base/api/settings" -d '{"execution": {"publisher": "hold"}}' >/dev/null
  local ask1
  ask1=$(api "$base/api/state" | jq -r '[.messages[] | select(.docket == "D-1" and (.options | index("Open PR")))][0].id // empty')
  [ -n "$ask1" ] || fail "D-1 missing Open PR ask"
  api -X POST "$base/api/messages/$ask1/reply" -d '{"body": "", "choice": "Open PR"}' >/dev/null
  for _ in $(seq 40); do
    "$wh" effect ls --docket D-1 --json 2>/dev/null | jq -e '[.effects[] | select(.state == "authorized")] | length == 3' >/dev/null 2>&1 && break
    sleep 0.25
  done
  "$wh" effect ls --docket D-1 --json | jq -e '[.effects[] | select(.state == "authorized")] | length == 3' >/dev/null ||
    fail "D-1 should have 3 authorized effects: $("$wh" effect ls --docket D-1 --json)"
  "$wh" effect ls --docket D-2 --json | jq -e '[.effects[] | select(.state == "proposed")] | length == 3' >/dev/null ||
    fail "D-2 should have 3 proposed effects: $("$wh" effect ls --docket D-2 --json)"
  local pre_cursor
  pre_cursor=$(feed_snapshot_cursor "$base")

  # Stop hub and copy wheelhouse.db + WAL files together so Store::restore_from replays the WAL cleanly!
  api -X POST "$base/api/hub/stop" -d '{}' >/dev/null 2>&1 || true
  m4_wait_stop "$(cat "$g/pid")" 30 || fail "t20 hub did not stop cleanly on /api/hub/stop"
  rm -f "$g/pid"
  mkdir -p "$g/backup"
  cp "$g/state/wheelhouse.db"* "$g/backup/"

  # Restart with publisher ON + WH_FAULT=publisher.sending@3 so push (#1) and pr_create (#2)
  # complete on origin + fake-gh, and reviewers_request (#3) aborts BEFORE sending!
  step "[C1] T20: partially complete provider chain (push + PR done, reviewers_request killed), then wh store restore"
  start_c1 "publisher.sending@3"
  api -X POST "$base/api/settings" -d '{"execution": {"publisher": "on"}}' >/dev/null
  m4_wait_fault "$(cat "$g/pid")" "publisher.sending@3" "$g/hub.log" 60 || fail "t20 hub did not abort at publisher.sending@3"
  rm -f "$g/pid"
  jq -se '[.[] | select(.kind == "pr")] | length == 1' "$g/gh/writes.jsonl" >/dev/null || fail "PR #45 not written before rollback"
  jq -se '[.[] | select(.kind == "rerequest")] | length == 0' "$g/gh/writes.jsonl" >/dev/null || fail "rerequest should not have been written before rollback"

  # Roll back wheelhouse.db via supported CLI `wh store restore`!
  "$wh" store restore "$g/backup/wheelhouse.db" --json >"$g/restore.out" 2>&1 || fail "wh store restore failed: $(cat "$g/restore.out")"
  start_c1 ""
  api -X POST "$base/api/settings" -d '{"execution": {"publisher": "on"}}' >/dev/null

  # Verify immediately after restore:
  # 1. Old feed cursor returns 410 (epoch rotated) and fresh snapshot works.
  local code410
  code410=$(feed_status_for "$base" "$pre_cursor")
  [ "$code410" = "410" ] || fail "old feed cursor returned HTTP $code410 instead of 410 after restore"
  local post_cursor
  post_cursor=$(feed_snapshot_cursor "$base")
  # 2. E13 moved D-1's 3 authorized effects -> unknown (reason=restored), while D-2's 3 stay proposed!
  "$wh" effect ls --docket D-1 --json | jq -e '
    ([.effects[] | select(.state == "unknown" and .reason == "restored")] | length) == 3
  ' >/dev/null || fail "E13 did not move D-1 chain to unknown(restored): $("$wh" effect ls --docket D-1 --json)"
  "$wh" effect ls --docket D-2 --json | jq -e '
    ([.effects[] | select(.state == "proposed")] | length) == 3
  ' >/dev/null || fail "E13 altered D-2 proposed effects: $("$wh" effect ls --docket D-2 --json)"
  ok "[C1] T20 restore verified: feed 410, D-1 3/3 unknown(restored), D-2 3/3 stayed proposed"

  # 3. Wait for real 120 s ABSENCE_AFTER_MS -> single effective publisher reconciles push & pr_create via E9,
  #    and reviewers_request (PrRef::Parent) settles on its own right after pr_create confirms (no manual lookup)!
  step "[C1] T20: wait for real 120 s reconciliation -> complete manifest (0 dupes, child confirms on its own)"
  for _ in $(seq 300); do
    "$wh" effect ls --docket D-1 --json 2>/dev/null | jq -e '
      any(.effects[]; .kind == "push" and .state == "confirmed") and
      any(.effects[]; .kind == "pr_create" and .state == "confirmed")
    ' >/dev/null 2>&1 && break
    sleep 0.5
  done
  # Child must confirm on its own within ~15 s of its parent confirming (no wh effect lookup nudge).
  for _ in $(seq 30); do
    "$wh" effect ls --docket D-1 --json 2>/dev/null | jq -e '([.effects[] | select(.state == "confirmed")] | length) == 3' >/dev/null 2>&1 && break
    sleep 0.5
  done
  local manifest_d1
  manifest_d1=$("$wh" effect ls --docket D-1 --json)
  jq -e '([.effects[] | select(.state == "confirmed")] | length) == 3' <<<"$manifest_d1" >/dev/null ||
    fail "T20 D-1 chain did not reconcile to 3 confirmed effects on its own: $manifest_d1"
  # Verify complete reconciliation manifest via `wh effect show` for every D-1 effect!
  local eid_push eid_pr eid_rr
  eid_push=$(jq -r '.effects[] | select(.kind == "push") | .effect' <<<"$manifest_d1")
  eid_pr=$(jq -r '.effects[] | select(.kind == "pr_create") | .effect' <<<"$manifest_d1")
  eid_rr=$(jq -r '.effects[] | select(.kind == "reviewers_request") | .effect' <<<"$manifest_d1")
  "$wh" effect show "$eid_push" --json | jq -e '.state == "confirmed" and .receipt.kind == "pushed" and any(.lookups[]; .found == "found")' >/dev/null ||
    fail "T20 push manifest missing found lookup: $("$wh" effect show "$eid_push" --json)"
  "$wh" effect show "$eid_pr" --json | jq -e '.state == "confirmed" and .receipt.kind == "pr" and .receipt.number == 45 and any(.lookups[]; .found == "found")' >/dev/null ||
    fail "T20 pr_create manifest missing found lookup: $("$wh" effect show "$eid_pr" --json)"
  "$wh" effect show "$eid_rr" --json | jq -e '.state == "confirmed" and .receipt.kind == "requested" and ([.lookups[] | select(.found == "failed")] | length) == 0' >/dev/null ||
    fail "T20 reviewers_request manifest unexpected: $("$wh" effect show "$eid_rr" --json)"
  # Zero duplicate PR writes; exactly 1 rerequest sent after reconciliation; D-2 still proposed!
  jq -se '[.[] | select(.kind == "pr")] | length == 1' "$g/gh/writes.jsonl" >/dev/null || fail "T20 duplicated PR write!"
  jq -se '[.[] | select(.kind == "rerequest")] | length == 1' "$g/gh/writes.jsonl" >/dev/null || fail "T20 expected 1 rerequest write!"
  "$wh" effect ls --docket D-2 --json | jq -e '([.effects[] | select(.state == "proposed")] | length) == 3' >/dev/null ||
    fail "T20 auto-sent a Proposed effect!"
  feed_changes_since "$base" "$post_cursor" | jq -e --arg e1 "$eid_push" --arg e2 "$eid_pr" --arg e3 "$eid_rr" \
    'any(.changes[]; .subject.kind == "effect" and .subject.effect == $e1) and any(.changes[]; .subject.kind == "effect" and .subject.effect == $e2) and any(.changes[]; .subject.kind == "effect" and .subject.effect == $e3)' >/dev/null ||
    fail "T20 change feed missing reconciled effects"
  ok "[C1] T20 provider half passed: 1 PR (E9 Found, 0 dupes), 1 push (E9 Found), 1 rerequest (E10->E5->E6), D-2 stayed Proposed, full manifest verified"
}

# ==============================================================================
# GROUP C2: publisher.sending (on push) + publisher.confirmed (on pr_create)
# ==============================================================================
run_group_c2() {
  local g="$t/c2"
  local port_c=$((port0 + 5))
  local base="http://127.0.0.1:$port_c"
  local sock_c
  sock_c=$(mktemp -u /tmp/wh-eff-c2.XXXX).sock
  mkdir -p "$g/home" "$g/gh" "$g/state" "$g/checkout"
  printf '%s' "$sock_c" >"$g/sock"
  echo you >"$g/gh/login"

  fail() {
    printf '\n[Group C2] FAIL: %s\n' "$*" >&2
    printf '\n[Group C2] Build: %s\n' "$(api "$base/api/build" 2>/dev/null)" >&2
    printf '\n[Group C2] Effects: %s\n' "$(api "$base/api/v1/effects" 2>/dev/null)" >&2
    printf '\n[Group C2] Hub log (tail -35):\n' >&2
    tail -35 "$g/hub.log" >&2 || true
    exit 1
  }

  local origin_api="$g/origin/acme/api.git"
  git init --bare --quiet -b main "$origin_api"
  git clone --quiet "$origin_api" "$g/checkout/api" 2>/dev/null
  (
    cd "$g/checkout/api"
    git config user.email you@example.com; git config user.name You
    printf 'export const x = 1;\n' >index.ts
    git add . && git commit --quiet -m "chore: seed" && git push --quiet origin HEAD:main
  )

  jq -nc --arg home "$g/home" '{sessions: [], home: $home, host_id: "host-c2", instance_id: "rex-boot-1"}' >"$g/rex.json"
  jq -nc '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0}' >"$g/hc.json"
  echo '{"fleet": {"node": "studiops", "prefix": "D"}}' >"$g/settings.json"
  cat >"$g/build.lua" <<EOF
return {
  repos = { ["acme/api"] = { checkout = "$g/checkout/api", checks = { test = "true" } } },
  gates = { plan = "auto", push = "ask" },
  prereview = { reviewers = {} },
}
EOF

  export HOME="$g/home" USER=you WH_STATE="$g/state" WH_SOCKET="$sock_c" WH_HTTP="127.0.0.1:$port_c" \
    WH_SETTINGS="$g/settings.json" WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_RUNTIME=rex \
    WH_REX="$here/fake-rex" WH_WORLD="$g/rex.json" WH_HC="$here/fake-hc" WH_HC_WORLD="$g/hc.json" \
    WH_HERDR_APP=/usr/bin/true WH_GH="$here/fake-gh" WH_FAKE_GH="$g/gh" WH_GIT_BASE="$g/origin" \
    WH_BUILD_CONFIG="$g/build.lua" WH_REVIEW_CONFIG="$g/none.lua" WH_BUILD_DATA="$g/build" \
    WH_BUILD_POLL_SECONDS=2 WH_LOOP_STEP_MS=250

  start_c2() { # [WH_FAULT]
    WH_FAULT="${1:-}" "$wh" serve >>"$g/hub.log" 2>&1 &
    printf '%s' "$!" >"$g/pid"
    m4_wait_hub "$base" 60 || fail "c2 hub didn't start"
    m4_wait_embedded_worker "$base" 60 >/dev/null || fail "c2 embedded worker didn't become active"
  }

  step "[C2] kill point publisher.sending: E5 committed on push, aborts before git push"
  start_c2 "publisher.sending"
  api -X POST "$base/api/dockets" -d '{"title": "Kill points sending and confirmed"}' >/dev/null
  api -X POST "$base/api/dockets/D-1/intent" -d '{"body": "Test kill points.\n\n## Acceptance\n- [ ] Works"}' >/dev/null
  api -X POST "$base/api/build/start" -d '{"from": "D-1", "repo": "acme/api"}' >/dev/null
  for _ in $(seq 80); do api "$base/api/build" | jq -e '.tasks[] | select(.docket == "D-1" and .phase == "planning")' >/dev/null 2>&1 && break; sleep 0.25; done
  local wt
  wt=$(m4_wait_role_cwd "$base" D-1 builder builder ".tmp/inputs/brief/plan.md" "$g/rex.json")
  write_valid_plan "$wt" "Ship D-1."
  say_in "$wt" PLAN_READY status.txt
  for _ in $(seq 80); do api "$base/api/build" | jq -e '.tasks[] | select(.docket == "D-1" and .phase == "building")' >/dev/null 2>&1 && break; sleep 0.25; done
  api "$base/api/build" | jq -e '.tasks[] | select(.docket == "D-1" and .phase == "building")' >/dev/null || fail "C2 D-1 did not advance to building"
  wt=$(m4_wait_role_cwd "$base" D-1 builder builder ".tmp/inputs/brief/build.md" "$g/rex.json")
  printf 'export const x = 2;\n' >"$wt/index.ts"
  git -C "$wt" add -A -- . ':!.tmp' && git -C "$wt" commit --quiet -m "feat: x=2"
  local head_c2
  head_c2=$(at "$wt")
  printf '{"title": "feat: x=2", "body": "Sets x=2.", "draft": true}\n' >"$wt/.tmp/pr.json"
  say_in "$wt" BUILT status.txt
  for _ in $(seq 80); do api "$base/api/build" | jq -e '.tasks[] | select(.docket == "D-1" and .phase == "checking")' >/dev/null 2>&1 && break; sleep 0.25; done
  local n cwt
  n=$(api "$base/api/build" | jq -r '.tasks[] | select(.docket == "D-1") | .check_n')
  cwt=$(m4_wait_role_cwd "$base" D-1 checker checker ".tmp/inputs/brief/check.md" "$g/rex.json")
  mkdir -p "$cwt/.tmp/check"
  jq -nc '{verdict: "pass", summary: "ok", findings: []}' >"$cwt/.tmp/check/check-$n.json"
  say_in "$cwt" CHECKED checker-status.txt
  for _ in $(seq 80); do api "$base/api/build" | jq -e '.tasks[] | select(.docket == "D-1" and .phase == "open_gate")' >/dev/null 2>&1 && break; sleep 0.25; done
  local ask_id
  ask_id=$(api "$base/api/state" | jq -r '[.messages[] | select(.docket == "D-1" and (.options | index("Open PR")))][0].id // empty')
  api -X POST "$base/api/messages/$ask_id/reply" -d '{"body": "", "choice": "Open PR"}' >/dev/null

  m4_wait_fault "$(cat "$g/pid")" "publisher.sending" "$g/hub.log" 60 || fail "c2 hub did not abort at publisher.sending"
  rm -f "$g/pid"
  # Verify nothing was pushed to bare origin before publisher.sending abort!
  local extra_refs
  extra_refs=$(git --git-dir="$origin_api" for-each-ref --format='%(refname:short)' refs/heads/ | grep -v '^main$' || true)
  [ -z "$extra_refs" ] || fail "publisher.sending leaked a branch push ($extra_refs)"
  ok "[C2] studio-ps aborted at publisher.sending (SIGABRT + fault log) before git push (0 branches pushed)"

  # Restart armed with WH_FAULT=publisher.confirmed@2:
  # @1 = push E6 (after 120 s absence proof -> E10 -> E5 -> push -> E6);
  # @2 = pr_create E6 (commits Confirmed with handled_at NULL, then aborts before hook!).
  step "[C2] wait 120 s for publisher.sending E10 recovery -> trigger publisher.confirmed@2 on pr_create"
  start_c2 "publisher.confirmed@2"
  "$wh" effect ls --docket D-1 --json | jq -e 'any(.effects[]; .kind == "push" and .state == "unknown" and .reason == "publisher_restarted")' >/dev/null ||
    fail "push not unknown(publisher_restarted) after publisher.sending: $("$wh" effect ls --docket D-1 --json)"
  m4_wait_fault "$(cat "$g/pid")" "publisher.confirmed@2" "$g/hub.log" 180 || fail "c2 hub did not abort at publisher.confirmed@2"
  rm -f "$g/pid"
  # Push landed once and PR #45 was created once before publisher.confirmed aborted!
  local br_c2
  br_c2=$(git --git-dir="$origin_api" for-each-ref --format='%(refname:short)' refs/heads/ | grep -v '^main$' | head -1)
  [ -n "$br_c2" ] && [ "$(git --git-dir="$origin_api" rev-parse "$br_c2")" = "$head_c2" ] || fail "push did not recover after publisher.sending"
  jq -se '[.[] | select(.kind == "pr")] | length == 1' "$g/gh/writes.jsonl" >/dev/null || fail "PR #45 not written before publisher.confirmed@2"
  ok "[C2] publisher.sending recovered via E10->E5->E6; studio-ps aborted at publisher.confirmed on pr_create"

  # Restart unarmed -> boot re-drives unhandled pr_create hook once!
  step "[C2] restart after publisher.confirmed: boot re-drives hook once (pr_number=45, 1 opened event)"
  start_c2 ""
  for _ in $(seq 60); do
    api "$base/api/build" | jq -e '.tasks[] | select(.docket == "D-1" and .state == "open" and .pr_number == 45)' >/dev/null 2>&1 && break
    sleep 0.25
  done
  api "$base/api/build" | jq -e '.tasks[] | select(.docket == "D-1" and .state == "open" and .pr_number == 45)' >/dev/null ||
    fail "publisher.confirmed hook redrive did not set pr_number=45"
  "$wh" effect ls --docket D-1 --json | jq -e 'any(.effects[]; .kind == "pr_create" and .state == "confirmed" and .handled_at != null)' >/dev/null ||
    fail "pr_create handled_at not set after boot hook redrive"
  api "$base/api/dockets/D-1" | jq -e '[.entries[] | select(.data.what == "build-event" and .data.event == "opened" and .data.pr == 45)] | length == 1' >/dev/null ||
    fail "docket D-1 missing single opened event after publisher.confirmed redrive: $(api "$base/api/dockets/D-1" | jq -c '[.entries[] | {kind, body, data}]')"
  jq -se '[.[] | select(.kind == "pr")] | length == 1' "$g/gh/writes.jsonl" >/dev/null || fail "publisher.confirmed redrive wrote duplicate PR"
  ok "[C2] publisher.sending + publisher.confirmed both recovered cleanly (pr_number=45, handled_at set, 1 PR write)"
}

# --- Launch all 4 parallel scenario groups and collect results ----------------
groups=${EFFECTS_GROUPS:-"A B C1 C2"}
step "running qualification group(s) in parallel ($groups)"
g_entries=()
for gn in $groups; do
  case "$gn" in
    A) (run_group_a) >"$t/group-a.log" 2>&1 & g_entries+=("A:$!:$t/group-a.log") ;;
    B) (run_group_b) >"$t/group-b.log" 2>&1 & g_entries+=("B:$!:$t/group-b.log") ;;
    C1) (run_group_c1) >"$t/group-c1.log" 2>&1 & g_entries+=("C1:$!:$t/group-c1.log") ;;
    C2) (run_group_c2) >"$t/group-c2.log" 2>&1 & g_entries+=("C2:$!:$t/group-c2.log") ;;
    *) fail "unknown group: $gn" ;;
  esac
done

failed=0
for pair in "${g_entries[@]}"; do
  name="${pair%%:*}"
  rest="${pair#*:}"
  pid="${rest%%:*}"
  log="${rest#*:}"
  rc=0
  wait "$pid" || rc=$?
  if [ "$rc" = 0 ]; then
    printf '  ok   group %-3s\n' "$name"
    grep -E '^(== |   ok: )' "$log" || true
  else
    failed=$((failed + 1))
    printf '\n==== FAIL group %s (exit %s) ====\n' "$name" "$rc" >&2
    cat "$log" >&2
  fi
done

if [ "$failed" -gt 0 ]; then
  printf '\nEffects qualification failed: %s group(s) failed.\n' "$failed" >&2
  exit 1
fi
printf '\nEffects qualification (T13, T14, T15, T20 provider half, all 6 M4 kill points): every step passed.\n'
