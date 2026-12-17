#!/usr/bin/env bash
# Full P05 48-hour simulated soak on stand-ins (docs/fleet-v2.md §30.3, V24,
# M5-P): 24 simulated hours of mixed agents, Review, and Build rounds through
# the real publisher against scripts/fake-gh on FakeClock, then a 24-hour
# offline backlog with the control plane down, restart, and drain.
#
#   scripts/p05-e2e.sh
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}"/wh-p05-script.XXXXXX)
cleanup() { rm -rf "$scratch"; }
trap cleanup EXIT

test_bin=$(cargo test --release --no-run --bin wh --manifest-path "$root/Cargo.toml" --message-format=json \
  | python3 -c 'import json,sys; bins=[json.loads(l)["executable"] for l in sys.stdin if l.startswith("{") and json.loads(l).get("executable")]; print(bins[-1])')

export HOME="$scratch/home"
mkdir -p "$HOME"

"$test_bin" control::sim::p05::tests::p05_full_simulated_48h_soak_and_backlog \
  --exact --ignored --nocapture --test-threads=1
