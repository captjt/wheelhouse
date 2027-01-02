# Wheelhouse. `just` lists the recipes.

default:
    @just --list

# The web app's packages, exactly as locked.
deps:
    cd ./web && npm ci --no-audit --no-fund

# The docs site (site/, getwheelhouse.dev): its packages on a Node
# they support, its types (a warning fails), the CSP's tests, a build that
# fails on any warning, and every built page's CSP checked against it.
check-site:
    #!/usr/bin/env bash
    set -euo pipefail
    cd ./site
    npm ci --no-audit --no-fund --engine-strict
    npm run check
    npm test
    out=$(npm run build 2>&1) || { echo "$out"; exit 1; }
    if grep -E '\[WARN\]|\[ERROR\]' <<<"$out"; then echo "site: the build warned"; exit 1; fi
    npm run --silent check-csp
    echo "site: built $(grep -oE '[0-9]+ page\(s\)' <<<"$out")"

# The docs site with hot reload on :4321.
site:
    cd ./site && npm ci --no-audit --no-fund && npm run dev

# Build the web app into web/dist, rewriting only what changed, so an
# unchanged app doesn't make cargo relink the hub (scripts/web-build.sh).
web: deps
    scripts/web-build.sh

# Build the web app, then the binary (the app is built into it).
build: web
    cargo build --release

# Every check a pull request needs to pass: formatting, the Rust tests and
# clippy, the web app's types and tests, the docs site, the Mac app's build
# and tests, and the release scripts and workflow.
check: deps
    cargo fmt --check
    cargo test
    cargo clippy --all-targets -- -D warnings
    cd ./web && npm run typecheck && npm test
    just check-site
    just check-app
    just check-release

# Lint the release scripts, Kubernetes/Yard scripts, installer, Helm chart, and workflow (brew install shellcheck actionlint helm).
check-release:
    #!/usr/bin/env bash
    set -euo pipefail
    shellcheck -x -P SCRIPTDIR/../.. scripts/release/*.sh
    shellcheck -s sh scripts/install.sh
    shellcheck deploy/k8s/*.sh
    shellcheck -s sh deploy/k8s/wh-yard-entrypoint
    ruby -ryaml -e 'YAML.load_file(".github/workflows/release.yml")'
    if command -v actionlint >/dev/null 2>&1; then
      actionlint .github/workflows/release.yml
    else
      echo "check-release: note: actionlint not installed (brew install actionlint); verified YAML syntax only" >&2
    fi
    scripts/release/test-install.sh
    scripts/release/test-release-sync.sh
    deploy/k8s/test-wh-yard-entrypoint.sh
    if command -v helm >/dev/null 2>&1; then
      deploy/k8s/test-chart.sh
    else
      echo "check-release: note: helm not installed (brew install helm); skipped deploy/k8s/test-chart.sh" >&2
    fi

# The Mac app: its tests, and a release build. Needs Xcode 26 (Swift 6.2).
check-app:
    cd ./mac && swift test && swift build -c release

# Every end-to-end suite, side by side (scripts/e2e.sh), each on a scratch hub of its own
# with stand-ins for Rex, gh and GitHub (scripts/e2e.sh): a Build
# end to end, the plan, the PR, two address rounds, and the merge; the Rex
# runtime suite; Settings; several agents on one docket across hosts; shared
# dockets; teams, a workspace hub and two members' hubs (docs/teams.md);
# Review, when the author pushes mid-round; and Fleet v2's suites (runs,
# workers, placement, effects, providers; docs/fleet.md). `just e2e review` runs
# only the suites named so, and `just e2e -j 1` one at a time.
[doc("Every end-to-end suite, side by side (scripts/e2e.sh).")]
e2e *args:
    scripts/e2e.sh {{args}}

# The GCP Terraform for a workspace hub: formatting, validation, and its
# tests against a mocked provider (no project needed). Needs Terraform 1.7+.
check-gcp:
    terraform fmt -check -recursive ./examples/workspace/gcp
    cd ./examples/workspace/gcp/module && terraform init -backend=false -input=false >/dev/null && terraform validate && terraform test
    cd ./examples/workspace/gcp/example && terraform init -backend=false -input=false >/dev/null && terraform validate

# Set VERSION in Cargo, the web app and the CHANGELOG, for a release PR (docs/releasing.md).
bump VERSION:
    scripts/release/bump.sh "{{VERSION}}"

# Tag VERSION on main once every check passes here; GitHub Actions builds and publishes it.
release VERSION:
    scripts/release/tag.sh "{{VERSION}}"

# The whole release from this Mac instead of GitHub Actions (no build attestations).
release-local VERSION:
    scripts/release/local.sh "{{VERSION}}"

# Build the macOS release tarball into dist/, without publishing anything.
dist VERSION:
    scripts/release/dist-macos.sh "{{VERSION}}" dist

# Build Wheelhouse.app and put it in ~/Applications.
app:
    ./mac/build.sh --install

# Format the Rust code (rustfmt.toml).
fmt:
    cargo fmt

# Put `wh` on your PATH (~/.cargo/bin).
install: web
    cargo install --path . --locked

# Put `wh` on your PATH (~/.cargo/bin) without building the web bundle (for thin workers).
install-worker:
    cargo install --path . --locked

# Install, then run the hub at login (a LaunchAgent), with the agents'
# hooks and skill, and the Mac app. Refuses to overwrite an active thin
# worker unless WH_FORCE_HUB=1 is set; use `just update` after pulling.
[doc("Install and run the control-plane hub LaunchAgent, hooks, skill, and Mac app.")]
setup:
    #!/usr/bin/env bash
    set -euo pipefail
    worker_plist="$HOME/Library/LaunchAgents/dev.wheelhouse.worker.plist"
    sock="${WH_SOCKET:-${WH_STATE:-$HOME/.local/state/wheelhouse}/wh.sock}"
    live_mode=""
    if [ -S "$sock" ]; then
      live_mode=$(curl -fsS --max-time 2 --unix-socket "$sock" http://localhost/api/v1/worker/mode 2>/dev/null || true)
    fi
    if [ "${WH_FORCE_HUB:-}" != "1" ] && { [ -f "$worker_plist" ] || [[ "$live_mode" == *'"mode":"worker"'* ]] || [[ "$live_mode" == *'"mode": "worker"'* ]]; }; then
      echo "setup: refusing to run 'just setup' on a thin worker Mac." >&2
      echo "  'wh up' would stop and remove dev.wheelhouse.worker.plist and start a full hub." >&2
      echo "  Use 'just update' (or 'just setup-worker') to upgrade a thin worker." >&2
      echo "  To intentionally convert this Mac into a full hub, run: WH_FORCE_HUB=1 just setup" >&2
      exit 1
    fi
    just install
    wh setup --hub --no-app
    just app

# Install `wh` without building the web bundle, restart the thin worker
# LaunchAgent (`wh up --worker`), refresh hooks and skill, and rebuild
# Wheelhouse.app only if already installed.
[doc("Install wh without web bundle, run the thin worker LaunchAgent, hooks, and skill.")]
setup-worker: install-worker
    #!/usr/bin/env bash
    set -euo pipefail
    wh setup --worker --no-app
    if [ -d "/Applications/Wheelhouse.app" ] || [ -d "$HOME/Applications/Wheelhouse.app" ]; then
      just app
    fi

# Upgrade this Mac in place while preserving its role: thin worker
# (`dev.wheelhouse.worker.plist` or running worker daemon) runs `just setup-worker`;
# control-plane hub (`dev.wheelhouse.hub.plist` or running hub) runs `just setup`.
[doc("Upgrade this Mac in place while preserving its role (hub vs thin worker).")]
update:
    #!/usr/bin/env bash
    set -euo pipefail
    hub_plist="$HOME/Library/LaunchAgents/dev.wheelhouse.hub.plist"
    worker_plist="$HOME/Library/LaunchAgents/dev.wheelhouse.worker.plist"
    has_hub=0
    [ -f "$hub_plist" ] && has_hub=1
    has_worker=0
    [ -f "$worker_plist" ] && has_worker=1
    if [ "$has_hub" -eq 1 ] && [ "$has_worker" -eq 1 ]; then
      echo "update: both LaunchAgents exist on this Mac:" >&2
      echo "  - $hub_plist" >&2
      echo "  - $worker_plist" >&2
      echo "Remove the unintended plist or pick the role explicitly:" >&2
      echo "  - thin worker:       just setup-worker" >&2
      echo "  - control-plane hub: WH_FORCE_HUB=1 just setup" >&2
      exit 1
    fi
    if [ "$has_worker" -eq 1 ]; then
      echo "update: detected thin worker ($worker_plist); running just setup-worker"
      exec just setup-worker
    fi
    if [ "$has_hub" -eq 1 ]; then
      echo "update: detected control-plane hub ($hub_plist); running just setup"
      exec just setup
    fi
    sock="${WH_SOCKET:-${WH_STATE:-$HOME/.local/state/wheelhouse}/wh.sock}"
    live_mode=""
    if [ -S "$sock" ]; then
      live_mode=$(curl -fsS --max-time 2 --unix-socket "$sock" http://localhost/api/v1/worker/mode 2>/dev/null || true)
    fi
    if [[ "$live_mode" == *'"mode":"worker"'* ]] || [[ "$live_mode" == *'"mode": "worker"'* ]]; then
      echo "update: detected running thin worker on $sock; running just setup-worker"
      exec just setup-worker
    fi
    if [[ "$live_mode" == *'"mode":"hub"'* ]] || [[ "$live_mode" == *'"mode": "hub"'* ]]; then
      echo "update: detected running control-plane hub on $sock; running just setup"
      exec just setup
    fi
    echo "update: could not detect whether this Mac is a control-plane hub or a thin worker." >&2
    echo "  Neither $hub_plist nor $worker_plist exists, and no daemon answered on $sock." >&2
    echo "  Run 'just setup' (control-plane hub) or 'just setup-worker' (thin worker) explicitly." >&2
    exit 1

# On a copy of your dockets with nothing live: wh-dev, :7600, Wheelhouse
# Dev.app and ⇧⌥⌘K, never meeting the daily ones (scripts/dev-install.sh).
# Install or update Wheelhouse Dev: this checkout beside the daily install.
dev-install:
    scripts/dev-install.sh

# Copy the daily dockets into Wheelhouse Dev again.
dev-sync:
    ~/.local/bin/wh-dev sync

# Take Wheelhouse Dev away (its dockets stay until you delete them).
dev-remove:
    scripts/dev-install.sh --remove

# Run the hub from this checkout, in the foreground.
serve: build
    ./target/release/wh serve

# The web app with hot reload, against a running hub (http://localhost:5180).
dev:
    cd ./web && npm run dev

# The README's screenshots (the web app, on a Mac and a phone, and
# Wheelhouse.app) and the social preview card, from a made-up world; then
# the Teams ones, from a made-up workspace (docs/teams-guide.md); then a
# made-up control plane and the Mac enrolled as its worker (docs/fleet.md).
[doc("Every screenshot, from made-up worlds.")]
screenshots:
    scripts/screenshots.sh
    scripts/team-screenshots.sh
    scripts/workers-screenshots.sh

# Make the screenshots' made-up world and keep it running, for `just shots`.
shots-serve:
    scripts/screenshots.sh --serve

# Only the screenshots you name, by their names in docs/images: globs
# welcome, web, Mac (mac-*) and Teams alike, as `just shots 'traffic-*'
# mac-traffic-dark`. From the world `just shots-serve` keeps when there is
# one, in seconds; `just shots -l` lists the names (scripts/shots.sh).
[doc("Only the screenshots you name; `just shots -l` lists them.")]
[positional-arguments]
shots *names:
    scripts/shots.sh "$@"
