#!/usr/bin/env bash
# Full P04 qualification on stand-ins (docs/fleet-v2.md §30.3, M5-P):
# 300 visible agents (50 simulated workers x 6) over real loopback HTTP to a
# scratch `wh serve` hub, 20 real panes in `scripts/fake-rex`, 60 simultaneous
# asks per kind, >= 500 status changes/s bursts, 3 `scripts/fake-phone.py feed`
# clients, and seeded faults (restarts, dropped/duplicated exchanges, 410s).
#
#   scripts/p04-e2e.sh
#   E2E_PORT_SHIFT=36000 scripts/p04-e2e.sh
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}"/wh-p04-script.XXXXXX)
cleanup() { rm -rf "$scratch"; }
trap cleanup EXIT

cargo build --release --quiet --bin wh --manifest-path "$root/Cargo.toml"
test_bin=$(cargo test --release --no-run --bin wh --manifest-path "$root/Cargo.toml" --message-format=json \
  | python3 -c 'import json,sys; bins=[json.loads(l)["executable"] for l in sys.stdin if l.startswith("{") and json.loads(l).get("executable")]; print(bins[-1])')

export HOME="$scratch/home"
mkdir -p "$HOME"
shift_by=${E2E_PORT_SHIFT:-0}
export P04_PORT=$((7830 + shift_by))
export P04_WH_BIN="$root/target/release/wh"

"$test_bin" control::sim::p04::tests::p04_full_simulated_three_hundred_agents_and_feed \
  --exact --ignored --nocapture --test-threads=1
