# Shared helpers for M4 Fleet v2 end-to-end suites (`review-e2e.sh`,
# `build-e2e.sh`, `effects-e2e.sh`). Sourced, not executed directly.
# Callers define `fail` for suite-specific diagnostics.
# shellcheck shell=bash

step() { printf '\n== %s\n' "$*"; }
ok() { printf '   ok: %s\n' "$*"; }
api() { curl -fsS -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@"; }
at() { git -C "$1" rev-parse HEAD; }
s7() { printf '%s' "${1:0:7}"; }
say_in() { mkdir -p "$1/.tmp"; printf '%s\n' "$2" >"$1/.tmp/$3"; }

# Wait until a hub answers GET /api/state on `url`.
m4_wait_hub() { # url [tries]
  local url=$1 tries=${2:-60}
  for _ in $(seq "$tries"); do
    api "$url/api/state" >/dev/null 2>&1 && return 0
    sleep 0.25
  done
  return 1
}

# Wait until a hub aborts at a WH_FAULT kill point (`point` or `point@N`),
# requiring SIGABRT (exit 134) and the exact fault line from `src/fault.rs` in `log`.
m4_wait_fault() { # pid point log [seconds]
  local pid=$1 spec=$2 log=$3 secs=${4:-60}
  local pname=${spec%@*} pnth=1 rc=0
  if [[ "$spec" == *@* ]]; then
    pnth=${spec#*@}
  fi
  for _ in $(seq $((secs * 4))); do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" 2>/dev/null || rc=$?
      [ "$rc" -eq 134 ] || {
        printf 'm4_wait_fault(%s): expected SIGABRT (134), got exit %s\n' "$spec" "$rc" >&2
        return 1
      }
      grep -qF -- "fault: ${pname} (time ${pnth}): a fault point aborts the hub here" "$log" || {
        printf 'm4_wait_fault(%s): fault line missing in %s\n' "$spec" "$log" >&2
        return 1
      }
      return 0
    fi
    sleep 0.25
  done
  return 1
}

# Wait until a hub stops cleanly (exit 0), e.g. after POST /api/hub/stop.
m4_wait_stop() { # pid [seconds]
  local pid=$1 secs=${2:-30} rc=0
  for _ in $(seq $((secs * 4))); do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" 2>/dev/null || rc=$?
      [ "$rc" -eq 0 ] && return 0
      printf 'm4_wait_stop: expected exit 0, got %s\n' "$rc" >&2
      return 1
    fi
    sleep 0.25
  done
  return 1
}

# Stop a hub PID cleanly if running.
m4_stop_pid() { # pid
  local pid=${1:-}
  [ -n "$pid" ] || return 0
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 40); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.25
  done
  kill -9 "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

# Wait until the embedded worker on `base` is active and current, printing its label.
m4_wait_embedded_worker() { # base [tries]
  local base=$1 tries=${2:-60} lbl=""
  for _ in $(seq "$tries"); do
    lbl=$(api "$base/api/v1/workers" 2>/dev/null | jq -r '.workers[] | select(.kind == "embedded" and .state == "active" and .observation.quality == "current") | .label' | head -1)
    if [ -n "$lbl" ]; then
      printf '%s\n' "$lbl"
      return 0
    fi
    sleep 0.25
  done
  return 1
}

# Poll GET /api/v1/runs/<run_id> until `jq -e <expr>` succeeds.
m4_wait_run() { # base what run_id jq_expr [tries]
  local base=$1 what=$2 run_id=$3 expr=$4 tries=${5:-120}
  for _ in $(seq "$tries"); do
    api "$base/api/v1/runs/$run_id" 2>/dev/null | jq -e "$expr" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$what"
}

# Find the running attempt's workspace cwd via GET /api/v1/runs?docket=<d> and
# one or more fake-rex world files.
m4_wait_role_cwd() { # base docket role_kind label_substr input_file world_file [world_file2...]
  local base=$1 docket=$2 role_kind=$3 label_sub=$4 input_file=$5
  shift 5
  local bid cwd="" wf
  for _ in $(seq 120); do
    bid=$(api "$base/api/v1/runs?docket=$docket" 2>/dev/null | jq -r --arg k "$role_kind" --arg l "$label_sub" \
      '[.runs[] | select(.role.kind == $k and (.role.label // "" | contains($l)) and .status == "running")][0].attempts[-1].binding.block // empty' 2>/dev/null || true)
    if [ -n "$bid" ]; then
      cwd=""
      for wf in "$@"; do
        [ -f "$wf" ] || continue
        cwd=$(jq -r --arg b "$bid" '.sessions[].windows[].blocks[] | select(.block_id == $b) | .cwd // empty' "$wf" 2>/dev/null || true)
        [ -n "$cwd" ] && break
      done
      if [ -n "$cwd" ] && [ -d "$cwd" ] && { [ -z "$input_file" ] || [ -f "$cwd/$input_file" ]; }; then
        printf '%s\n' "$cwd"
        return 0
      fi
    fi
    sleep 0.5
  done
  fail "no running $role_kind ($label_sub) pane on $docket with workspace${input_file:+ and $input_file}; runs: $(api "$base/api/v1/runs?docket=$docket" 2>/dev/null | jq -c '[.runs[] | {role, status, queue, block: (.attempts[-1].binding.block // null)}]' 2>/dev/null)"
}

# Start an enrolled worker hub (no local repo clones unless configured in its
# review/build configs), invite & enroll it with the control plane at `base`,
# wait until active & current, and write its PID to `pid_file` and worker ID to
# `id_file`.
m4_start_enrolled_worker() { # wh base name b_dir b_port b_sock b_world b_home roles projects pid_file id_file [none_lua] [slots]
  local wh=$1 base=$2 name=$3 b_dir=$4 b_port=$5 b_sock=$6 b_world=$7 b_home=$8
  local roles=$9 projects=${10} pid_file=${11} id_file=${12} none_lua=${13:-"$b_dir/none.lua"} slots=${14:-}
  local b_url="http://127.0.0.1:$b_port"
  mkdir -p "$b_dir/state"
  if [ -n "$slots" ]; then
    jq -nc --arg n "$name" --argjson s "$slots" '{fleet: {node: $n, prefix: "M"}, execution: {slots: $s}}' >"$b_dir/settings.json"
  else
    jq -nc --arg n "$name" '{fleet: {node: $n, prefix: "M"}}' >"$b_dir/settings.json"
  fi
  if [ ! -f "$b_world" ]; then
    jq -nc --arg home "$b_home" --arg h "host-$name" '{sessions: [], home: $home, host_id: $h, instance_id: "rex-boot-1"}' >"$b_world"
  fi
  WH_STATE="$b_dir/state" WH_SOCKET="$b_sock" WH_HTTP="127.0.0.1:$b_port" WH_SETTINGS="$b_dir/settings.json" \
    WH_WORLD="$b_world" WH_BUILD_CONFIG="$none_lua" WH_REVIEW_CONFIG="$none_lua" WH_LINEAR_OFF=1 WH_FAULT="" \
    "$wh" serve >"$b_dir/hub.log" 2>&1 &
  printf '%s' "$!" >"$pid_file"
  m4_wait_hub "$b_url" 60 || fail "worker hub $name didn't start"

  local inv code wid
  inv=$("$wh" workers invite "$name" --projects "$projects" --roles "$roles" --json) || fail "workers invite $name: $inv"
  code=$(jq -r .code <<<"$inv")
  printf '%s\n' "$code" | WH_STATE="$b_dir/state" WH_SOCKET="$b_sock" WH_HTTP="127.0.0.1:$b_port" \
    WH_SETTINGS="$b_dir/settings.json" WH_WORLD="$b_world" WH_BUILD_CONFIG="$none_lua" WH_REVIEW_CONFIG="$none_lua" WH_FAULT="" \
    "$wh" worker enroll --server "$base" --code - --name "$name" >/dev/null || fail "worker enroll $name failed"
  for _ in $(seq 80); do
    "$wh" workers show "$name" --json 2>/dev/null | jq -e '.observation.quality == "current" and .state == "active"' >/dev/null 2>&1 && break
    sleep 0.25
  done
  wid=$("$wh" workers show "$name" --json 2>/dev/null | jq -r '.worker // empty')
  [ -n "$wid" ] && [ "$wid" != "null" ] || fail "worker $name did not register"
  printf '%s' "$wid" >"$id_file"
}

# Write the Review `gh` wrapper around `scripts/fake-gh`.
# Reads `$WH_GH_DIR/head` (or per-PR `$WH_GH_DIR/pr-<n>.meta.json` when present)
# for Review's GraphQL/view/diff/checks calls and delegates all REST API calls
# (including publisher writes and lookups) to `scripts/fake-gh`.
m4_write_review_gh() { # dest fake_gh_path
  local dest=$1 fake_gh=$2
  cat >"$dest" <<EOF
#!/bin/bash
set -euo pipefail
d=\$WH_GH_DIR
# Resolve PR number and repo if given on the command line (for multi-PR suites).
pr_num=45
pr_repo="acme/api"
prev=""
for a in "\$@"; do
  if [ "\$prev" = "-R" ] || [ "\$prev" = "--repo" ]; then
    pr_repo="\$a"
  elif [[ "\$a" =~ ^[0-9]+\$ ]] && [ "\$prev" != "-n" ]; then
    pr_num="\$a"
  fi
  prev="\$a"
done
meta="\$d/pr-\${pr_num}.meta.json"
if [ -f "\$meta" ]; then
  h=\$(jq -r .head "\$meta")
  title=\$(jq -r .title "\$meta")
  branch=\$(jq -r .branch "\$meta")
  author=\$(jq -r .author "\$meta")
  pr_repo=\$(jq -r .repo "\$meta")
  origin_dir=\$(jq -r .origin "\$meta")
  files_json=\$(jq -c '.files // [{path: "src/app.rs"}]' "\$meta")
  adds=\$(jq -r '.additions // 30' "\$meta")
else
  h=\$(cat "\$d/head")
  title="Retry with backoff"
  branch="retries"
  author="dana"
  origin_dir="\${ORIGIN:-}"
  files_json='[{"path":"src/app.rs"}]'
  adds=30
fi
case "\$*" in
  'auth git-credential'*) cat >/dev/null || true ;;
  'api graphql'*viewer*)
    if [ -f "\$d/viewer.json" ]; then
      cat "\$d/viewer.json"
    else
      jq -nc --arg h "\$h" --arg t "\$title" --arg a "\$author" --arg r "\$pr_repo" --argjson n "\$pr_num" '{data: {viewer: {login: "you"}, search: {nodes: []},
        r1: {p45: {number: \$n, title: \$t, url: ("https://github.com/" + \$r + "/pull/" + (\$n | tostring)), state: "OPEN", isDraft: false, headRefOid: \$h, author: {login: \$a}}}}}'
    fi ;;
  'api graphql'*) echo '{"data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": []}}}}}' ;;
  'pr view '*' --json headRefOid --jq .headRefOid') echo "\$h" ;;
  'pr view'*)
    jq -nc --arg h "\$h" --arg t "\$title" --arg b "\$branch" --arg a "\$author" --arg r "\$pr_repo" \
      --argjson n "\$pr_num" --argjson files "\$files_json" --argjson adds "\$adds" \
      '{number: \$n, title: \$t, url: ("https://github.com/" + \$r + "/pull/" + (\$n | tostring)), state: "OPEN",
        body: "", author: {login: \$a}, baseRefName: "main", headRefName: \$b, headRefOid: \$h, isDraft: false,
        labels: [], files: \$files, commits: [], additions: \$adds, deletions: 0, changedFiles: (\$files | length)}' ;;
  'pr diff'*) git --git-dir="\$origin_dir" diff "main...\$h" ;;
  'pr checks'*) echo '[]' ;;
  *) exec "$fake_gh" "\$@" ;;
esac
EOF
  chmod +x "$dest"
}
