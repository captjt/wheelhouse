# A scratch hub on stand-ins for Fleet v2's runs, sourced by
# scripts/t05-e2e.sh and scripts/runs-e2e.sh. Each hub has its own home,
# state, socket, port and settings, and a fake-rex world whose new panes
# really run their argv ("exec_argv"), so Fleet v2's wrapper registers, is
# activated and execs the agent: a stand-in `claude` (/bin/sleep run by a
# link named claude, so its process is named claude), never the real one. The hub's PATH and
# its login shell's (a stand-in SHELL, which the worker reads its agents'
# PATH from) hold only the stand-ins and the system's folders. Nothing
# here touches your Rex, Herdr, GitHub, Linear or ~/.config.
#
# The caller sets `here` (scripts/) before sourcing it.
# shellcheck shell=bash

# A hub's folder: its stand-ins, world and settings. Its socket is under
# /tmp: a unix socket's path must be short.
hub_setup() { # dir port
  local d=$1
  mkdir -p "$d/bin" "$d/real" "$d/home/code/api" "$d/home/code/web" "$d/state"
  d=$(cd "$d" && pwd -P)
  # A link, not a copy: macOS kills a copied system binary. Run by this
  # path, its process is named claude.
  ln -sf /bin/sleep "$d/real/claude"
  ln -sf "$(command -v jq)" "$d/bin/jq"
  cat >"$d/bin/shell" <<EOF
#!/bin/sh
# The login shell the worker reads its agents' PATH from: the stand-ins first.
PATH="$d/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export PATH
exec /bin/sh -c "\$2"
EOF
  cat >"$d/bin/claude" <<EOF
#!/bin/sh
# A stand-in for Claude Code, never the real agent: it says it's idle (OSC
# 7501), then waits as a process named claude. Its words are ignored.
printf '\033]7501;state=idle\007'
exec "$d/real/claude" 3600
EOF
  chmod +x "$d/bin/shell" "$d/bin/claude"
  jq -n --arg home "$d/home" '{home: $home, exec_argv: true, host_id: "host-runs", instance_id: "rex-boot-1",
    sessions: [{session_id: "session:wheelhouse", label: "wheelhouse", windows: []}]}' >"$d/rex.json"
  jq -n '{terminals: [], sent: [], keys: [], focused: [], restarts: 0, n: 0, machines: []}' >"$d/hc.json"
  [ -f "$d/settings.json" ] || echo '{}' >"$d/settings.json"
  printf '%s' "$(mktemp -u /tmp/wh-runs.XXXXXX).sock" >"$d/sock"
  printf '%s' "$2" >"$d/port"
}

# Run a command as the hub's (its environment), e.g. `as_hub "$d" "$wh" run ls`.
as_hub() { # dir command...
  local d=$1
  shift
  ${hub_exec:+exec} env -u CLAUDE_CONFIG_DIR -u CODEX_HOME -u REX_SESSION -u REX_BLOCK -u REX_CLIENT -u REX_SERVER \
    -u HC_TERMINAL_ID -u HC_SCOPE -u HC_TERMINAL_SOCKET -u WH_FAULT \
    HOME="$d/home" USER=you SHELL="$d/bin/shell" PATH="$d/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
    WH_STATE="$d/state" WH_SOCKET="$(cat "$d/sock")" WH_HTTP="127.0.0.1:$(cat "$d/port")" WH_SETTINGS="$d/settings.json" \
    WH_TAILNET=off WH_NOTIFY=off WH_LINEAR_OFF=1 WH_GH=/usr/bin/false WH_TAILSCALE=/usr/bin/false WH_RUNTIME=rex \
    WH_REX="$here/fake-rex" WH_WORLD="$d/rex.json" WH_HC="$here/fake-hc" WH_HC_WORLD="$d/hc.json" WH_HERDR_APP=/usr/bin/true \
    WH_REVIEW_CONFIG="$d/none.lua" WH_BUILD_CONFIG="$d/none.lua" WH_BUILD_DATA="$d/build" WH_REVIEW_DATA="$d/review" \
    "$@"
}

hub_base() { printf 'http://127.0.0.1:%s' "$(cat "$1/port")"; }
# A call to the hub's HTTP API: its body, failing on a status of 400 or more.
hapi() { # dir path [curl args...]
  local d=$1 p=$2
  shift 2
  curl -fsS -m 30 -H 'x-wheelhouse: 1' -H 'content-type: application/json' "$@" "$(hub_base "$d")$p"
}

# Start the hub (`serve`, with the given binary and any VAR=value first) and
# wait until it answers. Its pid is kept in $d/pid, its log is $d/hub.log.
hub_serve() { # dir binary [VAR=value...]
  local d=$1 bin=$2
  shift 2
  # exec: the pid kept is the hub's own, not a subshell's around it.
  (hub_exec=1 as_hub "$d" env "$@" "$bin" serve) >>"$d/hub.log" 2>&1 &
  local pid=$!
  printf '%s' "$pid" >"$d/pid"
  local i
  for i in $(seq 120); do
    hapi "$d" /api/state >/dev/null 2>&1 && return 0
    kill -0 "$pid" 2>/dev/null || return 1
    sleep 0.25
  done
  return 1
}

# Until the embedded worker's link has registered: before that, a start
# takes M0's path.
hub_linked() { # dir
  local i
  for i in $(seq 120); do
    hapi "$1" /api/v1/workers 2>/dev/null | jq -e '.workers | length > 0 and all(.last_seen_at != null)' >/dev/null 2>&1 && return 0
    sleep 0.25
  done
  return 1
}

# The hub's exit, once it ends by itself (a fault point): its status in $d/exit.
hub_ended() { # dir seconds
  local d=$1 pid i
  pid=$(cat "$d/pid")
  for i in $(seq $(($2 * 4))); do
    if ! kill -0 "$pid" 2>/dev/null; then
      local rc=0
      wait "$pid" 2>/dev/null || rc=$?
      printf '%s' "$rc" >"$d/exit"
      return 0
    fi
    sleep 0.25
  done
  return 1
}

hub_stop() { # dir
  local pid
  pid=$(cat "$1/pid" 2>/dev/null) || return 0
  kill "$pid" 2>/dev/null || true
  local i
  for i in $(seq 40); do kill -0 "$pid" 2>/dev/null || break; sleep 0.25; done
  kill -9 "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

# The hub gone, then its world: fake-rex's monitors end each pane's program
# when its world goes.
hub_cleanup() { # dir
  hub_stop "$1"
  rm -f "$1/rex.json" "$(cat "$1/sock" 2>/dev/null)"
}

# Change the world as fake-rex does: one writer at a time.
world() { # dir filter [jq args...]
  local d=$1 f=$2
  shift 2
  until mkdir "$d/rex.json.lock" 2>/dev/null; do sleep 0.05; done
  jq "$@" "$f" "$d/rex.json" >"$d/rex.json.tmp" && mv "$d/rex.json.tmp" "$d/rex.json"
  rmdir "$d/rex.json.lock"
}
creates() { jq '.creates // 0' "$1/rex.json"; }
panes() { jq -c '[.sessions[].windows[].blocks[] | {block_id, label, process, pid}]' "$1/rex.json"; }

db() { sqlite3 "$1/state/wheelhouse.db" "$2"; }
jdb() { sqlite3 "$1/state/worker/journal.db" "$2"; }

# A start as `wh start` sends it: POST /api/agents/start with its request
# ID. The body goes to stdout and the status to $d/status.
start_req() { # dir request-id cwd prompt [docket]
  local d=$1 body
  body=$(jq -nc --arg cwd "$3" --arg p "$4" --arg dk "${5:-}" '{app: "claude-code", cwd: $cwd, prompt: $p, title: null, docket: (if $dk == "" then null else $dk end), host: null}')
  curl -sS -m 60 -o "$d/start.body" -w '%{http_code}' -H 'x-wheelhouse: 1' -H 'content-type: application/json' \
    -H "x-wh-request-id: $2" -X POST -d "$body" "$(hub_base "$d")/api/agents/start" >"$d/status" 2>/dev/null || true
  cat "$d/start.body" 2>/dev/null || true
}
new_rid() { od -An -N16 -tx1 /dev/urandom | tr -d ' \n'; }

# A docket's record, as the API reads it: the kinds, and a run's milestones.
entries() { hapi "$1" "/api/dockets/$2" | jq -c '.entries'; }
count_kind() { entries "$1" "$2" | jq --arg k "$3" '[.[] | select(.kind == $k)] | length'; }
count_run() { entries "$1" "$2" | jq --arg e "$3" '[.[] | select(.kind == "observed" and .data.what == "run" and .data.event == $e)] | length'; }

# Every run, live or ended.
runs() { hapi "$1" '/api/v1/runs?status=all' | jq -c '.runs'; }

# Until `command` succeeds, for `seconds`; else says `what` and fails.
until_s() { # what seconds command...
  local what=$1 n=$2 i
  shift 2
  for i in $(seq $((n * 4))); do
    "$@" >/dev/null 2>&1 && return 0
    sleep 0.25
  done
  echo "timed out after ${n}s: $what" >&2
  return 1
}
