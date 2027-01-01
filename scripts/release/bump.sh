#!/usr/bin/env bash
# Set the version for a release everywhere it's written (Cargo.toml,
# Cargo.lock, web/package.json and its lock, charts/wheelhouse-yard/Chart.yaml,
# charts/wheelhouse-yard/values.yaml, deploy/k8s/values-cloud-example.yaml;
# Info.plist takes Cargo's at build; deploy/k8s/values-mbp-kind.yaml stays at
# tag: dev), and make CHANGELOG.md's `## Unreleased` its entry, dated today,
# under a fresh empty `## Unreleased`. Commit it in a PR; once it's on
# main, `just release VERSION` tags it.
#
#   scripts/release/bump.sh VERSION
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/release/lib.sh

version=${1:-}
check_version "$version"
! git rev-parse -q --verify "refs/tags/v$version" >/dev/null || die "v$version is tagged already"
! older "$version" "$(cargo_version)" || die "$version is older than $(cargo_version), the version now"
grep -qx '## Unreleased' CHANGELOG.md || die "CHANGELOG.md has no '## Unreleased' section to release"
[[ -n $(changelog_section Unreleased | tr -d '[:space:]') ]] || die "CHANGELOG.md's Unreleased section is empty: say what's in $version first"

bump_values_tags() {
  local file=$1 v=$2
  awk -v v="$v" '
    /repository:[[:space:]]*ghcr\.io\/captjt\/wh-(yard-connector|sandbox-rex|sandbox-worker)([[:space:]]|$)/ { print; want = 1; next }
    want && /^[[:space:]]*#/ { print; next }
    want && /^[[:space:]]*tag:/ {
      match($0, /^[[:space:]]*/)
      print substr($0, 1, RLENGTH) "tag: \"" v "\""
      want = 0
      next
    }
    want { want = 0 }
    { print }
  ' "$file" > "$file.new" && mv "$file.new" "$file"
}

sed -i.bak "/^\[package\]/,/^\[/s/^version = \".*\"/version = \"$version\"/" Cargo.toml && rm Cargo.toml.bak
# Cargo.lock's own entry, by hand: cargo would want the network for it,
# and `cargo build --locked` (dist-macos.sh) refuses a lock that's wrong.
awk -v v="$version" '
  $0 == "name = \"wheelhouse\"" { print; mine = 1; next }
  mine && /^version = / { print "version = \"" v "\""; mine = 0; next }
  { print }
' Cargo.lock > Cargo.lock.new && mv Cargo.lock.new Cargo.lock
(cd web && npm version "$version" --no-git-tag-version --allow-same-version >/dev/null)

awk -v v="$version" '
  /^version:[[:space:]]*/ { print "version: " v; next }
  /^appVersion:[[:space:]]*/ { print "appVersion: \"" v "\""; next }
  { print }
' charts/wheelhouse-yard/Chart.yaml > charts/wheelhouse-yard/Chart.yaml.new \
  && mv charts/wheelhouse-yard/Chart.yaml.new charts/wheelhouse-yard/Chart.yaml
bump_values_tags charts/wheelhouse-yard/values.yaml "$version"
bump_values_tags deploy/k8s/values-cloud-example.yaml "$version"

awk -v v="$version" -v d="$(date +%Y-%m-%d)" '
  !done && $0 == "## Unreleased" { print; print ""; print "## " v " (" d ")"; done = 1; next }
  { print }
' CHANGELOG.md > CHANGELOG.md.new && mv CHANGELOG.md.new CHANGELOG.md
check_sources "$version"
say "now at $version: commit it (chore(release): $version) in a PR, then just release $version on main"
