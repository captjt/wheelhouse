#!/usr/bin/env bash
# Take only the screenshots you name, by their names in docs/images
# (without .png), globs welcome: the web app's, Wheelhouse.app's (mac-*),
# the Teams ones (team-*, phone-team-*, mac-team-*), the fleet's (fleet-*,
# phone-fleet-*, mac-fleet-*: paired hubs, and a control plane with its
# worker) and the social card (social-preview). The rest of docs/images stays as it is.
#
# A world `just shots-serve` keeps is shot from again, in seconds (after
# building the web app, so a change to it shows). Otherwise only the worlds
# the names need are made, and only the named shots are taken from them.
#
#   scripts/shots.sh 'traffic-*'                    # Traffic, web, both looks
#   scripts/shots.sh docket-light 'mac-traffic-*'   # one web shot, two Mac ones
#   scripts/shots.sh 'team-inbox-*' 'mac-team-*'    # from the Teams world
#   scripts/shots.sh -l                             # every name
#   scripts/shots.sh -n 'mac-*'                     # say what it would take
#
# Wheelhouse.app renders a shot in both looks, so naming one look of a Mac
# shot takes both.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
port=${PORT:-7438}

usage() { sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'; }
[ $# -gt 0 ] || { usage >&2; exit 2; }
case $1 in -h | --help) usage; exit 0 ;; esac

main_names=$("$here/screenshots.sh" --names)
team_names=$("$here/team-screenshots.sh" --names)
fleet_names=$("$here/fleet-screenshots.sh" --names)
workers_names=$("$here/workers-screenshots.sh" --names)
dry=""
if [ "$1" = -n ]; then dry=1; shift; [ $# -gt 0 ] || { usage >&2; exit 2; }; fi
if [ "$1" = -l ] || [ "$1" = --list ]; then
  printf '%s\n%s\n%s\n%s\n' "$main_names" "$team_names" "$fleet_names" "$workers_names"
  exit 0
fi

# Which shots each name takes, by world and kind: comma-separated lists.
main_web="" main_mac="" team_web="" team_mac="" fleet_web="" fleet_mac="" workers_web="" workers_mac=""
add() { # list-var item: append, once
  local cur=${!1}
  case ",$cur," in *",$2,"*) return 0 ;; esac
  printf -v "$1" '%s' "${cur:+$cur,}$2"
}
set -f # the names are globs for these lists, never for files here
for pat in "$@"; do
  case $pat in -*) echo "unknown option: $pat" >&2; usage >&2; exit 2 ;; esac
  hit=""
  while IFS= read -r n; do
    # shellcheck disable=SC2254
    case $n in $pat) ;; *) continue ;; esac
    hit=1
    case $n in
      mac-*) m=${n#mac-}; m=${m%-light}; m=${m%-dark}; add main_mac "$m" ;;
      *) add main_web "$n" ;;
    esac
  done <<<"$main_names"
  while IFS= read -r n; do
    # shellcheck disable=SC2254
    case $n in $pat) ;; *) continue ;; esac
    hit=1
    case $n in
      mac-team-inbox-*) add team_mac inbox ;;
      mac-team-*) add team_mac team ;;
      *) add team_web "$n" ;;
    esac
  done <<<"$team_names"
  while IFS= read -r n; do
    # shellcheck disable=SC2254
    case $n in $pat) ;; *) continue ;; esac
    hit=1
    case $n in
      mac-fleet-*) add fleet_mac pen ;;
      *) add fleet_web "$n" ;;
    esac
  done <<<"$fleet_names"
  while IFS= read -r n; do
    # shellcheck disable=SC2254
    case $n in $pat) ;; *) continue ;; esac
    hit=1
    case $n in
      mac-fleet-*) m=${n#mac-fleet-}; m=${m%-light}; m=${m%-dark}; add workers_mac "$m" ;;
      *) add workers_web "$n" ;;
    esac
  done <<<"$workers_names"
  [ -n "$hit" ] || { echo "no shot is called \"$pat\" (scripts/shots.sh -l lists them)" >&2; exit 2; }
done
set +f
if [ -n "$dry" ]; then
  printf 'web:          %s\nmac:          %s\nteams web:    %s\nteams mac:    %s\nfleet web:    %s\nfleet mac:    %s\nworkers web:  %s\nworkers mac:  %s\n' "${main_web:--}" "${main_mac:--}" "${team_web:--}" "${team_mac:--}" "${fleet_web:--}" "${fleet_mac:--}" "${workers_web:--}" "${workers_mac:--}"
  exit 0
fi

if [ -n "$main_web$main_mac" ]; then
  served="$here/../.tmp/screenshots-world-$port"
  mode=""
  if [ -f "$served" ] && curl -fsS -o /dev/null -H 'x-wheelhouse: 1' "http://127.0.0.1:$port/api/state" 2>/dev/null; then
    mode=--again
    echo "from the world kept at http://127.0.0.1:$port"
  else
    echo "making the made-up world (just shots-serve keeps one, for next time)"
  fi
  SHOTS="${main_web:-none}" MAC_SHOTS="${main_mac:-none}" "$here/screenshots.sh" $mode
fi
if [ -n "$team_web$team_mac" ]; then
  echo "making the Teams world"
  SHOTS="${team_web:-none}" MAC_SHOTS="${team_mac:-none}" "$here/team-screenshots.sh"
fi
if [ -n "$fleet_web$fleet_mac" ]; then
  echo "making the two-Mac world"
  SHOTS="${fleet_web:-none}" MAC_SHOTS="${fleet_mac:-none}" "$here/fleet-screenshots.sh"
fi
if [ -n "$workers_web$workers_mac" ]; then
  echo "making the control plane and worker world"
  SHOTS="${workers_web:-none}" MAC_SHOTS="${workers_mac:-none}" "$here/workers-screenshots.sh"
fi
