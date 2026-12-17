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
# clippy, the web app's types and tests, and the Mac app's build and tests.
check: deps
    cargo fmt --check
    cargo test
    cargo clippy --all-targets -- -D warnings
    cd ./web && npm run typecheck && npm test
    just check-site
    just check-app

# The Mac app: its tests, and a release build. Needs Xcode 26 (Swift 6.2).
check-app:
    cd ./mac && swift test && swift build -c release

# Every end-to-end suite, side by side (scripts/e2e.sh), each on a scratch hub of its own
# with stand-ins for Rex, Herdr, gh and GitHub (scripts/e2e.sh): a Build
# end to end, the plan, the PR, two address rounds, and the merge, with the
# agents' panes in Rex and in Herdr; Rex and Herdr together; Settings;
# several agents on one docket across hosts; shared dockets; teams, a
# workspace hub and two members' hubs (docs/teams.md); Review, when the
# author pushes mid-round, in Rex and in Herdr; and two Macs' hubs side by
# side, D- and S- (docs/fleet.md). `just e2e review` runs only
# the suites named so, and `just e2e -j 1` one at a time.
[doc("Every end-to-end suite, side by side (scripts/e2e.sh).")]
e2e *args:
    scripts/e2e.sh {{args}}

# The GCP Terraform for a workspace hub: formatting, validation, and its
# tests against a mocked provider (no project needed). Needs Terraform 1.7+.
check-gcp:
    terraform fmt -check -recursive ./examples/workspace/gcp
    cd ./examples/workspace/gcp/module && terraform init -backend=false -input=false >/dev/null && terraform validate && terraform test
    cd ./examples/workspace/gcp/example && terraform init -backend=false -input=false >/dev/null && terraform validate

# Build Wheelhouse.app and put it in ~/Applications.
app:
    ./mac/build.sh --install

# Format the Rust code (rustfmt.toml).
fmt:
    cargo fmt

# Put `wh` on your PATH (~/.cargo/bin).
install: web
    cargo install --path . --locked

# Install, then run the hub at login (a LaunchAgent), with the agents'
# hooks and skill, and the Mac app. Run it again after pulling to update.
setup: install
    wh up
    wh hooks install
    wh skill install
    just app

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
# the Teams ones, from a made-up workspace (docs/teams-guide.md); then the
# two-Mac ones, from two made-up hubs paired with each other (docs/fleet.md);
# then a made-up control plane and the Mac enrolled as its worker.
[doc("Every screenshot, from made-up worlds.")]
screenshots:
    scripts/screenshots.sh
    scripts/team-screenshots.sh
    scripts/fleet-screenshots.sh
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
