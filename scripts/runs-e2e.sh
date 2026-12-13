#!/usr/bin/env bash
# Fleet v2's runs, end to end (docs/fleet-v2.md §14.2, M1-F): a scratch hub
# on stand-ins (scripts/runs-lib.sh), driven through its owner API and the
# `wh` CLI. Each step names what it proves.
#
# - T04: 100 identical submits at once make one run; 100 different submits
#   on 100 dockets make one run each, with no row lost or doubled.
#
#   scripts/runs-e2e.sh           # exits non-zero on the first failure
#   KEEP=1 scripts/runs-e2e.sh    # keep the scratch folder to look at
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
port=${PORT:-7770}
t=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/wh-runs.XXXXXX")" && pwd -P)
# shellcheck source=scripts/runs-lib.sh
. "$here/runs-lib.sh"
d=$t/hub

cleanup() {
  [ -f "$d/pid" ] && hub_cleanup "$d"
  # fake-rex's monitors may still be writing as they end: a second go.
  if [ -n "${KEEP:-}" ]; then echo "kept $t"; else sleep 1; rm -rf "$t" 2>/dev/null || { sleep 2; rm -rf "$t"; }; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
fail() {
  printf '\nFAIL: %s\n' "$*" >&2
  [ -f "$d/hub.log" ] && { printf '\nhub log:\n' >&2; tail -30 "$d/hub.log" >&2; }
  exit 1
}

[ -n "${WH_E2E_BUILT:-}" ] || cargo build --release --quiet --manifest-path "$root/Cargo.toml" # scripts/e2e.sh builds once
wh="$root/target/release/wh"

hub_setup "$d" "$port"
hub_serve "$d" "$wh" || fail "the hub didn't start: $(tail -5 "$d/hub.log")"
hub_linked "$d" || fail "the worker's link didn't register"

# A run request (§3.2) for a folder on this Mac, on a docket or a new one.
run_request() { # request-id [docket]
  jq -nc --arg r "$1" --arg dk "${2:-}" --arg path "$d/home/code/api" '{v: 1, request_id: $r, spec: {v: 1,
    target: (if $dk == "" then {kind: "new_docket"} else {kind: "docket", docket: $dk} end),
    role: {kind: "agent"}, agent: {app: "claude-code"}, prompt: {text: "T04"},
    workspace: {kind: "folder", path: $path}, placement: {mode: "auto"}}}'
}
# Submit it, keeping the status, the headers and the body under $2.
submit() { # body out
  curl -sS -m 60 -o "$2.body" -D "$2.headers" -w '%{http_code}\n' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
    -X POST -d "$1" "$(hub_base "$d")/api/v1/runs" >"$2.status" 2>"$2.err" || true
}

# ---- T04 ------------------------------------------------------------------------------

step "T04: 100 identical submits at once make one run"
# The panes these runs open stay empty: nothing runs in them, and nothing
# is left running after the suite.
world "$d" '.exec_argv = false | .play_wrapper = false'
mkdir -p "$t/same" "$t/each"
rid=$(new_rid)
body=$(run_request "$rid")
# Only the submits are waited for, never the hub (a child of this shell too).
calls=()
for i in $(seq 100); do
  submit "$body" "$t/same/$i" &
  calls+=("$!")
done
wait "${calls[@]}"
statuses=$(cat "$t"/same/*.status | sort | uniq -c | tr -s ' ')
[ "$(cat "$t"/same/*.status | sort -u)" = 202 ] || fail "not every identical submit was accepted: $statuses $(cat "$t"/same/1.body)"
runs_named=$(cat "$t"/same/*.body | jq -r '.run.run' | sort -u)
[ "$(wc -l <<<"$runs_named" | tr -d ' ')" = 1 ] || fail "identical submits named more than one run: $runs_named"
first=$(grep -Lis '^x-wh-replayed' "$t"/same/*.headers | wc -l | tr -d ' ')
[ "$first" = 1 ] || fail "$first first answers, not one (the rest replays)"
[ "$(db "$d" "SELECT count(*) FROM exec_runs")" = 1 ] || fail "exec_runs: $(db "$d" "SELECT count(*) FROM exec_runs")"
[ "$(db "$d" "SELECT count(*) FROM exec_requests")" = 1 ] || fail "exec_requests: $(db "$d" "SELECT count(*) FROM exec_requests")"
[ "$(db "$d" "SELECT count(*) FROM exec_attempts")" = 1 ] || fail "exec_attempts: $(db "$d" "SELECT count(*) FROM exec_attempts")"
D0=$(db "$d" "SELECT docket FROM exec_runs")
[ "$(count_run "$d" "$D0" requested)" = 1 ] || fail "run requested on $D0: $(count_run "$d" "$D0" requested)"
[ "$(db "$d" "SELECT count(*) FROM dockets")" = 1 ] || fail "dockets made: $(db "$d" "SELECT count(*) FROM dockets")"
ok "100 accepted (202), one run ($runs_named on $D0), one first answer and 99 replays, one request, attempt and docket, one run requested"

step "T04: 100 different submits on 100 dockets make one run each, with no row lost or doubled"
for i in $(seq 100); do
  hapi "$d" /api/dockets -X POST -d "{\"title\": \"T04 $i\"}" | jq -r .docket >>"$t/dockets"
done
[ "$(sort -u "$t/dockets" | wc -l | tr -d ' ')" = 100 ] || fail "100 dockets: $(sort -u "$t/dockets" | wc -l)"
i=0
calls=()
while read -r dk; do
  i=$((i + 1))
  submit "$(run_request "$(new_rid)" "$dk")" "$t/each/$i" &
  calls+=("$!")
done <"$t/dockets"
wait "${calls[@]}"
[ "$(cat "$t"/each/*.status | sort -u)" = 202 ] || fail "not every submit was accepted: $(cat "$t"/each/*.status | sort | uniq -c | tr -s ' ') $(grep -l -v 202 "$t"/each/*.status | head -1 | sed 's/status$/body/' | xargs cat)"
[ "$(cat "$t"/each/*.body | jq -r '.run.run' | sort -u | wc -l | tr -d ' ')" = 100 ] || fail "100 runs named"
[ "$(cat "$t"/each/*.body | jq -r '.run.docket' | sort -u)" = "$(sort -u "$t/dockets")" ] || fail "the runs' dockets aren't the 100 asked for"
[ -z "$(grep -lis '^x-wh-replayed' "$t"/each/*.headers)" ] || fail "a different submit was answered as a replay"
in_list=$(sed "s/.*/'&'/" "$t/dockets" | paste -sd, -)
[ "$(db "$d" "SELECT count(*) FROM exec_runs WHERE docket IN ($in_list)")" = 100 ] || fail "exec_runs on the 100: $(db "$d" "SELECT count(*) FROM exec_runs WHERE docket IN ($in_list)")"
[ -z "$(db "$d" "SELECT docket FROM exec_runs GROUP BY docket HAVING count(*) <> 1")" ] || fail "a docket with other than one run: $(db "$d" "SELECT docket, count(*) FROM exec_runs GROUP BY docket HAVING count(*) <> 1")"
[ "$(db "$d" "SELECT count(*) FROM exec_requests")" = 101 ] || fail "exec_requests: $(db "$d" "SELECT count(*) FROM exec_requests")"
[ -z "$(db "$d" "SELECT run_id FROM exec_runs r WHERE (SELECT count(*) FROM exec_attempts a WHERE a.run_id = r.run_id) <> 1")" ] || fail "a run with other than one attempt"
offers=$(db "$d" "SELECT count(*) || ' ' || count(DISTINCT run_id) FROM exec_outbox WHERE json_extract(body, '$.body.type') = 'offer'")
[ "$offers" = "101 101" ] || fail "Offers (all, runs): $offers"
bad=""
while read -r dk; do
  n=$(count_run "$d" "$dk" requested)
  [ "$n" = 1 ] || bad="$bad $dk:$n"
done <"$t/dockets"
[ -z "$bad" ] || fail "run requested, not once each:$bad"
ok "100 accepted (202), 100 runs on the 100 dockets, one each; 101 requests, one attempt and one Offer per run, one run requested per docket"

printf '\nruns: all passed\n'
