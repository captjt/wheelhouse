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

# Build the web app into web/dist.
web: deps
    cd ./web && npm run build

# Build the web app, then the binary (the app is built into it).
build: web
    cargo build --release

# Every check a pull request needs to pass: formatting, the Rust tests and
# clippy, the web app's types and tests, the Mac app's build and tests, and
# the release scripts and workflow.
check: deps
    cargo fmt --check
    cargo test
    cargo clippy --all-targets -- -D warnings
    cd ./web && npm run typecheck && npm test
    just check-site
    just check-app
    just check-release

# Lint the release scripts, the installer and the workflow (brew install shellcheck actionlint).
check-release:
    shellcheck -x -P SCRIPTDIR/../.. scripts/release/*.sh
    shellcheck -s sh scripts/install.sh
    actionlint .github/workflows/release.yml
    scripts/release/test-install.sh

# The Mac app: its tests, and a release build. Needs Xcode 26 (Swift 6.2).
check-app:
    cd ./mac && swift test && swift build -c release

# A Build end to end on a scratch hub, with stand-ins for Rex, Herdr, gh
# and GitHub: the plan, the PR, two address rounds, and the merge. Once
# with the agents' panes in Rex, once in Herdr. Then Rex and Herdr
# together: agents in each messaging, approved and started across both.
# Then several agents, in both, on one docket. Then teams: a workspace hub
# and two members' hubs sharing a docket (docs/teams.md). Then Review, when
# the author pushes mid-round.
e2e:
    scripts/build-e2e.sh rex
    PORT=7624 scripts/build-e2e.sh herdr
    scripts/runtimes-e2e.sh
    scripts/hosts-e2e.sh
    scripts/shared-e2e.sh
    scripts/team-e2e.sh
    scripts/review-e2e.sh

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

# Install, then wh setup (the hub at login, hooks, skill) and the Mac app; again after pulling.
setup: install
    wh setup --no-app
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
# the Teams ones, from a made-up workspace (docs/teams-guide.md).
screenshots:
    scripts/screenshots.sh
    scripts/team-screenshots.sh
