# Shared by the release scripts (docs/releasing.md). Sourced, never run.
# shellcheck shell=bash

# Used by the scripts that source this.
# shellcheck disable=SC2034
REPO=${WH_RELEASE_REPO:-captjt/wheelhouse}
# shellcheck disable=SC2034
IMAGE=${WH_RELEASE_IMAGE:-ghcr.io/captjt/wheelhouse-workspace}
# shellcheck disable=SC2034
IMAGE_CONNECTOR=${WH_RELEASE_IMAGE_CONNECTOR:-ghcr.io/captjt/wh-yard-connector}
# shellcheck disable=SC2034
IMAGE_SANDBOX_WORKER=${WH_RELEASE_IMAGE_SANDBOX_WORKER:-ghcr.io/captjt/wh-sandbox-worker}
# shellcheck disable=SC2034
IMAGE_SANDBOX_REX=${WH_RELEASE_IMAGE_SANDBOX_REX:-ghcr.io/captjt/wh-sandbox-rex}
# shellcheck disable=SC2034
K8S_IMAGES=("$IMAGE_CONNECTOR" "$IMAGE_SANDBOX_WORKER" "$IMAGE_SANDBOX_REX")
# shellcheck disable=SC2034
CHART_OCI=${WH_RELEASE_CHART_OCI:-oci://ghcr.io/captjt/charts}
# A tag made by `just release-local` carries this line: the release
# workflow leaves that tag to the Mac that built it.
# shellcheck disable=SC2034
LOCAL_TRAILER="Release-Build: local"

die() { echo "release: $*" >&2; exit 1; }
say() { echo "release: $*" >&2; }

# X.Y.Z, nothing else: tags, file names and URLs are built from it.
check_version() {
  [[ ${1:-} =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || die "${1:-(none)} isn't a version: X.Y.Z"
}

cargo_version() { sed -n '/^\[package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml | head -1; }
web_version() { sed -n 's/^  "version": "\(.*\)",$/\1/p' web/package.json | head -1; }
chart_version() { sed -n 's/^version:[[:space:]]*"\{0,1\}\([^"[:space:]]*\)"\{0,1\}[[:space:]]*$/\1/p' charts/wheelhouse-yard/Chart.yaml | head -1; }
chart_app_version() { sed -n 's/^appVersion:[[:space:]]*"\{0,1\}\([^"[:space:]]*\)"\{0,1\}[[:space:]]*$/\1/p' charts/wheelhouse-yard/Chart.yaml | head -1; }

# Verify every Wheelhouse GHCR image tag in a Helm values YAML file matches VERSION.
check_values_tags() {
  local file=$1 v=$2 bad
  bad=$(awk -v v="$v" '
    /repository:[[:space:]]*ghcr\.io\/captjt\/wh-(yard-connector|sandbox-rex|sandbox-worker)([[:space:]]|$)/ { want = 1; next }
    want && /^[[:space:]]*#/ { next }
    want && /^[[:space:]]*tag:/ {
      line = $0
      sub(/^[[:space:]]*tag:[[:space:]]*/, "", line)
      sub(/[[:space:]]*#.*$/, "", line)
      gsub(/^["'\'']|["'\'']$/, "", line)
      count++
      if (line != v) printf "%s:%d:%s ", FILENAME, NR, line
      want = 0
      next
    }
    want { want = 0 }
    END { if (count < 3) printf "%s:found_%d_tags ", FILENAME, count + 0 }
  ' "$file")
  [[ -z $bad ]] || die "$file image tags are not at $v ($bad): just bump $v first"
}

# The CHANGELOG section for a version, without its heading.
changelog_section() {
  awk -v v="$1" '
    /^## / { if (inside) exit; split($0, w, " "); if (w[2] == v) { inside = 1; next } }
    inside { print }
  ' CHANGELOG.md
}

# The tree is at VERSION everywhere, with a CHANGELOG entry.
check_sources() {
  local v=$1
  [[ $(cargo_version) == "$v" ]] || die "Cargo.toml is $(cargo_version), not $v: just bump $v first"
  [[ $(web_version) == "$v" ]] || die "web/package.json is $(web_version), not $v: just bump $v first"
  grep -q "^name = \"wheelhouse\"$" Cargo.toml || die "Cargo.toml isn't wheelhouse's"
  grep -Fq "version = \"$v\"" <(sed -n '/^name = "wheelhouse"$/,/^$/p' Cargo.lock) || die "Cargo.lock isn't at $v: just bump $v first"
  [[ $(chart_version) == "$v" ]] || die "charts/wheelhouse-yard/Chart.yaml version is $(chart_version), not $v: just bump $v first"
  [[ $(chart_app_version) == "$v" ]] || die "charts/wheelhouse-yard/Chart.yaml appVersion is $(chart_app_version), not $v: just bump $v first"
  check_values_tags charts/wheelhouse-yard/values.yaml "$v"
  check_values_tags deploy/k8s/values-cloud-example.yaml "$v"
  [[ -n $(changelog_section "$v" | tr -d '[:space:]') ]] || die "CHANGELOG.md has no entry for $v"
}

# Whether version A is older than version B (X.Y.Z each).
older() {
  [[ $1 != "$2" && $(printf '%s\n%s\n' "$1" "$2" | sort -t. -k1,1n -k2,2n -k3,3n | head -1) == "$1" ]]
}

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

# A tarball of DIR (relative to PARENT) with no owner names, no macOS
# metadata and no extended attributes, on bsdtar and GNU tar alike.
make_tarball() {
  local out=$1 parent=$2 dir=$3
  if tar --version 2>/dev/null | grep -q bsdtar; then
    COPYFILE_DISABLE=1 tar --no-mac-metadata --no-xattrs --uid 0 --gid 0 --uname root --gname wheel -czf "$out" -C "$parent" "$dir"
  else
    tar --owner=0 --group=0 --numeric-owner --sort=name -czf "$out" -C "$parent" "$dir"
  fi
}

# On main, clean, in step with origin, at VERSION, and vVERSION is free.
ready_to_tag() {
  local v=$1
  [[ $(git rev-parse --abbrev-ref HEAD) == main ]] || die "releases are tagged on main, and this is $(git rev-parse --abbrev-ref HEAD)"
  [[ -z $(git status --porcelain) ]] || die "the tree has changes: commit or stash them"
  git fetch --quiet --tags origin main
  [[ $(git rev-parse HEAD) == $(git rev-parse origin/main) ]] || die "main isn't origin/main: pull or push first"
  check_sources "$v"
  ! git rev-parse -q --verify "refs/tags/v$v" >/dev/null || die "v$v is tagged already"
  ! git ls-remote --exit-code --tags origin "refs/tags/v$v" >/dev/null || die "v$v is on origin already"
}

# Every check a PR needs, then the end-to-end runs: there is no CI, so they run here.
run_checks() {
  say "just check"
  just check
  say "just e2e"
  just e2e
}
