#!/usr/bin/env bash
# Offline unit tests for release version sync (lib.sh check_sources, bump.sh)
# and multi-arch tarball assembly (assemble.sh) in a disposable temp repo copy.
# Touches nothing in the working tree and needs no network or Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

tmp="$(mktemp -d)"
cleanup() { rm -rf "$tmp"; }
trap cleanup EXIT

passed=0
failed=0
pass() { passed=$((passed + 1)); printf 'PASS  %s\n' "$1"; }
fail() { failed=$((failed + 1)); printf 'FAIL  %s\n' "$1" >&2; }

# Create a minimal scratch repo mirroring only the files bump.sh / lib.sh / assemble.sh read.
repo="$tmp/repo"
mkdir -p "$repo/scripts/release" "$repo/web" "$repo/charts/wheelhouse-yard" "$repo/deploy/k8s"
cp "$ROOT/Cargo.toml" "$ROOT/Cargo.lock" "$ROOT/CHANGELOG.md" "$repo/"
cp "$ROOT/web/package.json" "$ROOT/web/package-lock.json" "$repo/web/"
cp "$ROOT/charts/wheelhouse-yard/Chart.yaml" "$ROOT/charts/wheelhouse-yard/values.yaml" "$repo/charts/wheelhouse-yard/"
cp "$ROOT/deploy/k8s/values-cloud-example.yaml" "$ROOT/deploy/k8s/values-mbp-kind.yaml" "$repo/deploy/k8s/"
cp "$ROOT/scripts/install.sh" "$repo/scripts/install.sh"
cp "$ROOT/scripts/release/lib.sh" "$ROOT/scripts/release/bump.sh" "$ROOT/scripts/release/assemble.sh" "$repo/scripts/release/"
chmod +x "$repo/scripts/install.sh" "$repo/scripts/release/bump.sh" "$repo/scripts/release/assemble.sh"

# Initialize a local git repo so `git rev-parse` in bump.sh succeeds offline.
git -C "$repo" init -q
git -C "$repo" config user.name test
git -C "$repo" config user.email test@example.invalid
git -C "$repo" add .
git -C "$repo" commit -q -m "init"

# 1. Verify current repo manifests (Chart.yaml, values.yaml, values-cloud-example.yaml) match Cargo.toml.
if (
  cd "$repo"
  # shellcheck disable=SC1091
  source scripts/release/lib.sh
  v="$(cargo_version)"
  [[ "$(chart_version)" == "$v" ]] || exit 1
  [[ "$(chart_app_version)" == "$v" ]] || exit 1
  check_values_tags charts/wheelhouse-yard/values.yaml "$v"
  check_values_tags deploy/k8s/values-cloud-example.yaml "$v"
); then
  pass "baseline: Chart.yaml and values files match Cargo.toml version"
else
  fail "baseline: Chart.yaml or values files out of sync with Cargo.toml"
fi

# 2. Run bump.sh to 0.2.0 and verify every file synced while values-mbp-kind.yaml stays :dev.
if (cd "$repo" && scripts/release/bump.sh 0.2.0 >/dev/null 2>&1); then
  pass "bump.sh 0.2.0 succeeds and passes check_sources"
else
  fail "bump.sh 0.2.0 failed"
fi

if grep -q '^version: 0.2.0$' "$repo/charts/wheelhouse-yard/Chart.yaml" \
  && grep -q '^appVersion: "0.2.0"$' "$repo/charts/wheelhouse-yard/Chart.yaml"; then
  pass "bump.sh updates charts/wheelhouse-yard/Chart.yaml version & appVersion"
else
  fail "bump.sh did not update Chart.yaml cleanly"
fi

if grep -q 'tag: stable' "$repo/charts/wheelhouse-yard/values.yaml"; then
  pass "bump.sh preserves tailscale tag: stable in values.yaml"
else
  fail "bump.sh corrupted tailscale tag in values.yaml"
fi

if [[ "$(grep -c 'tag: "0.2.0"' "$repo/charts/wheelhouse-yard/values.yaml")" -eq 3 ]]; then
  pass "bump.sh updates all 3 Wheelhouse image tags in values.yaml"
else
  fail "bump.sh did not update all 3 Wheelhouse image tags in values.yaml"
fi

if [[ "$(grep -c 'tag: "0.2.0"' "$repo/deploy/k8s/values-cloud-example.yaml")" -eq 5 ]]; then
  pass "bump.sh updates all 5 Wheelhouse image tags in values-cloud-example.yaml (connector + rex + rex-review)"
else
  fail "bump.sh did not update all 5 Wheelhouse image tags in values-cloud-example.yaml"
fi

if diff -q "$ROOT/deploy/k8s/values-mbp-kind.yaml" "$repo/deploy/k8s/values-mbp-kind.yaml" >/dev/null; then
  pass "bump.sh leaves deploy/k8s/values-mbp-kind.yaml untouched at tag: dev"
else
  fail "bump.sh modified deploy/k8s/values-mbp-kind.yaml"
fi

# 3. Verify check_sources catches drift in Chart.yaml, values.yaml, and values-cloud-example.yaml.
cp "$repo/charts/wheelhouse-yard/Chart.yaml" "$tmp/Chart.yaml.bak"
sed 's/^appVersion: "0.2.0"/appVersion: "0.1.0"/' "$tmp/Chart.yaml.bak" > "$repo/charts/wheelhouse-yard/Chart.yaml"
if ! (cd "$repo" && source scripts/release/lib.sh && check_sources 0.2.0 >/dev/null 2>&1); then
  pass "check_sources rejects Chart.yaml appVersion drift"
else
  fail "check_sources missed Chart.yaml appVersion drift"
fi
mv "$tmp/Chart.yaml.bak" "$repo/charts/wheelhouse-yard/Chart.yaml"

cp "$repo/deploy/k8s/values-cloud-example.yaml" "$tmp/cloud.yaml.bak"
sed 's/tag: "0.2.0"/tag: "0.1.0"/' "$tmp/cloud.yaml.bak" > "$repo/deploy/k8s/values-cloud-example.yaml"
if ! (cd "$repo" && source scripts/release/lib.sh && check_sources 0.2.0 >/dev/null 2>&1); then
  pass "check_sources rejects values-cloud-example.yaml image tag drift"
else
  fail "check_sources missed values-cloud-example.yaml image tag drift"
fi
mv "$tmp/cloud.yaml.bak" "$repo/deploy/k8s/values-cloud-example.yaml"

# 4. Verify assemble.sh handles both amd64-only and amd64+arm64 Linux tarballs cleanly.
dist1="$tmp/dist-amd64"
mkdir -p "$dist1"
printf 'mac' > "$dist1/wheelhouse-0.2.0-macos-arm64.tar.gz"
printf 'lin64' > "$dist1/wheelhouse-0.2.0-linux-x86_64.tar.gz"
if (cd "$repo" && scripts/release/assemble.sh 0.2.0 "$dist1" >/dev/null 2>&1) \
  && grep -q 'wheelhouse-0.2.0-linux-x86_64.tar.gz' "$dist1/SHA256SUMS" \
  && ! grep -q 'linux-aarch64' "$dist1/SHA256SUMS"; then
  pass "assemble.sh supports macOS + linux-x86_64 (local.sh compatibility)"
else
  fail "assemble.sh failed for macOS + linux-x86_64"
fi

dist2="$tmp/dist-multiarch"
mkdir -p "$dist2"
printf 'mac' > "$dist2/wheelhouse-0.2.0-macos-arm64.tar.gz"
printf 'lin64' > "$dist2/wheelhouse-0.2.0-linux-x86_64.tar.gz"
printf 'linarm' > "$dist2/wheelhouse-0.2.0-linux-aarch64.tar.gz"
if (cd "$repo" && scripts/release/assemble.sh 0.2.0 "$dist2" >/dev/null 2>&1) \
  && grep -q 'wheelhouse-0.2.0-linux-aarch64.tar.gz' "$dist2/SHA256SUMS" \
  && grep -q 'ghcr.io/captjt/wh-yard-connector:0.2.0' "$dist2/notes.md" \
  && grep -q 'oci://ghcr.io/captjt/charts/wheelhouse-yard' "$dist2/notes.md"; then
  pass "assemble.sh includes optional linux-aarch64 tarball, k8s images, and OCI chart in SHA256SUMS & notes.md"
else
  fail "assemble.sh failed for multi-arch dist"
fi

printf '\nSummary: %d passed, %d failed\n' "$passed" "$failed"
[[ "$failed" -eq 0 ]]
