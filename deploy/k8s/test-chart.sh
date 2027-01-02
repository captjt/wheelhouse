#!/usr/bin/env bash
# Automated Helm lint + template assertion suite for charts/wheelhouse-yard.
# Requires only `helm` and `jq` (plus standard POSIX utilities).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CHART="$ROOT/charts/wheelhouse-yard"
CLOUD_VALS="$ROOT/deploy/k8s/values-cloud-example.yaml"
KIND_VALS="$ROOT/deploy/k8s/values-mbp-kind.yaml"

command -v helm >/dev/null 2>&1 || { echo "test-chart: helm is required" >&2; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "test-chart: jq is required" >&2; exit 1; }

APP_VERSION="$(awk '/^appVersion:/ { gsub(/"/, "", $2); print $2; exit }' "$CHART/Chart.yaml")"
[[ -n "$APP_VERSION" ]] || { echo "test-chart: failed to parse appVersion from Chart.yaml" >&2; exit 1; }

TMP_DIR="$(mktemp -d)"
cleanup() { rm -rf "$TMP_DIR"; }
trap cleanup EXIT

passed=0
failed=0

pass() {
    passed=$((passed + 1))
    printf 'PASS  %s\n' "$1"
}

fail() {
    failed=$((failed + 1))
    printf 'FAIL  %s\n' "$1" >&2
}

# Extract a single YardTemplate YAML document by metadata.name from multi-doc Helm output.
extract_yard_template() {
    local rendered="$1"
    local name="$2"
    awk -v target="$name" '
        BEGIN { RS = "(^|\n)---\n" }
        $0 ~ /(^|\n)kind:[[:space:]]*YardTemplate([[:space:]]|$)/ &&
        $0 ~ ("(^|\n)  name:[[:space:]]*" target "([[:space:]]|$)") {
            print $0
            found = 1
            exit 0
        }
        END { if (!found) exit 1 }
    ' "$rendered"
}

# Extract spec.egress.hosts entries (one per line) from a single YardTemplate YAML doc.
extract_egress_hosts() {
    awk '
        /^  egress:[[:space:]]*$/ { in_egress = 1; next }
        in_egress && /^  [^[:space:]]/ { in_egress = 0; in_hosts = 0 }
        in_egress && /^    hosts:[[:space:]]*\[\][[:space:]]*$/ { in_hosts = 0; next }
        in_egress && /^    hosts:[[:space:]]*$/ { in_hosts = 1; next }
        in_hosts && /^    [^[:space:]]/ { in_hosts = 0 }
        in_hosts && /^      - / {
            line = $0
            sub(/^      - /, "", line)
            gsub(/^["'\'']|["'\'']$/, "", line)
            print line
        }
    '
}

# Extract spec.egress.inject JSON array from a single YardTemplate YAML doc (empty if absent).
extract_egress_inject() {
    awk '
        /^  egress:[[:space:]]*$/ { in_egress = 1; next }
        in_egress && /^  [^[:space:]]/ { in_egress = 0 }
        in_egress && /^    inject:[[:space:]]*/ {
            line = $0
            sub(/^    inject:[[:space:]]*/, "", line)
            print line
            exit 0
        }
    '
}

# Extract connector.json from the rendered ConfigMap.
extract_connector_json() {
    local rendered="$1"
    awk '
        /^  connector\.json:[[:space:]]*\|[[:space:]]*$/ { in_json = 1; next }
        in_json && /^(---|[^[:space:]])/ { in_json = 0 }
        in_json {
            line = $0
            sub(/^    /, "", line)
            print line
        }
    ' "$rendered"
}

assert_has_host() {
    local label="$1" hosts="$2" want="$3"
    if grep -Fxq "$want" <<<"$hosts"; then
        pass "$label"
    else
        fail "$label (missing host '$want')"
    fi
}

assert_lacks_host() {
    local label="$1" hosts="$2" forbid="$3"
    if grep -Fxq "$forbid" <<<"$hosts"; then
        fail "$label (forbidden host '$forbid' present)"
    else
        pass "$label"
    fi
}

assert_eq() {
    local label="$1" got="$2" want="$3"
    if [[ "$got" == "$want" ]]; then
        pass "$label"
    else
        fail "$label (got: ${got:-<empty>}, want: ${want:-<empty>})"
    fi
}

assert_render_fails() {
    local label="$1" expected_substr="$2"
    shift 2
    local out=""
    if out="$(helm template test "$CHART" \
        --set providerLabel=test-k8s \
        --set controlUrl=https://studio.example.ts.net:7500 \
        "$@" 2>&1)"; then
        fail "$label (expected helm template to fail, but it succeeded)"
    elif grep -Fq "$expected_substr" <<<"$out"; then
        pass "$label"
    else
        fail "$label (failed as expected, but missing '$expected_substr' in: $out)"
    fi
}

# ---- 1. Default values: lint + build hosts + NO inject field --------------------------
if helm lint "$CHART" \
    --set providerLabel=test-k8s \
    --set controlUrl=https://studio.example.ts.net:7500 >/dev/null; then
    pass "default values: helm lint passes"
else
    fail "default values: helm lint failed"
fi

default_out="$TMP_DIR/default.yaml"
helm template wheelhouse-yard "$CHART" \
    -n wheelhouse-system \
    --set providerLabel=test-k8s \
    --set controlUrl=https://studio.example.ts.net:7500 >"$default_out"

rex_tpl="$(extract_yard_template "$default_out" rex-wh)"
rex_hosts="$(printf '%s\n' "$rex_tpl" | extract_egress_hosts)"
rex_inject="$(printf '%s\n' "$rex_tpl" | extract_egress_inject)"
default_cfg="$(extract_connector_json "$default_out")"

assert_has_host "default rex-wh: includes api.anthropic.com" "$rex_hosts" "api.anthropic.com"
assert_has_host "default rex-wh: includes api.openai.com" "$rex_hosts" "api.openai.com"
assert_has_host "default rex-wh: includes chatgpt.com" "$rex_hosts" "chatgpt.com"
assert_has_host "default rex-wh: includes cloudcode-pa.googleapis.com" "$rex_hosts" "cloudcode-pa.googleapis.com"
assert_has_host "default rex-wh: includes github.com (build profile)" "$rex_hosts" "github.com"
assert_has_host "default rex-wh: includes registry.npmjs.org (build profile)" "$rex_hosts" "registry.npmjs.org"
assert_has_host "default rex-wh: includes crates.io (build profile)" "$rex_hosts" "crates.io"
assert_has_host "default rex-wh: includes pypi.org (build profile)" "$rex_hosts" "pypi.org"
assert_eq "default rex-wh: omits spec.egress.inject when egressAuth.inject is empty" "$rex_inject" ""
assert_eq "default connector.json: pools[0].egress_profile == build" \
    "$(jq -r '.pools[0].egress_profile' <<<"$default_cfg")" "build"

# ---- 2. values-cloud-example.yaml & values-mbp-kind.yaml ------------------------------
check_example_values() {
    local name="$1" vals_file="$2"
    shift 2

    if helm lint "$CHART" -f "$vals_file" "$@" >/dev/null; then
        pass "${name}: helm lint passes"
    else
        fail "${name}: helm lint failed"
    fi

    local out="$TMP_DIR/${name}.yaml"
    helm template wheelhouse-yard "$CHART" -n wheelhouse-system -f "$vals_file" "$@" >"$out"

    local build_tpl review_tpl review_hosts cfg
    build_tpl="$(extract_yard_template "$out" rex-wh)"
    review_tpl="$(extract_yard_template "$out" rex-review-wh)"
    review_hosts="$(printf '%s\n' "$review_tpl" | extract_egress_hosts)"
    cfg="$(extract_connector_json "$out")"

    if [[ -n "$build_tpl" && -n "$review_tpl" ]]; then
        pass "${name}: renders both rex-wh and rex-review-wh YardTemplates"
    else
        fail "${name}: missing rex-wh or rex-review-wh YardTemplate"
    fi

    # Required model API hosts on rex-review-wh.
    for h in \
        api.anthropic.com \
        api.openai.com \
        chatgpt.com \
        cloudcode-pa.googleapis.com \
        daily-cloudcode-pa.googleapis.com \
        autopush-cloudcode-pa.googleapis.com \
        generativelanguage.googleapis.com; do
        assert_has_host "${name} rex-review-wh: includes ${h}" "$review_hosts" "$h"
    done

    # Forbidden hosts on rex-review-wh.
    for h in \
        github.com \
        .github.com \
        .githubusercontent.com \
        registry.npmjs.org \
        crates.io \
        .crates.io \
        pypi.org \
        files.pythonhosted.org \
        .googleapis.com \
        claude.ai \
        auth.openai.com \
        accounts.google.com; do
        assert_lacks_host "${name} rex-review-wh: excludes ${h}" "$review_hosts" "$h"
    done

    assert_eq "${name} rex-review-wh: exact 7 review hosts" \
        "$(printf '%s\n' "$review_hosts" | grep -c .)" "7"
    assert_eq "${name} connector.json: rex egress_profile == build" \
        "$(jq -r '.pools[] | select(.template == "rex-wh") | .egress_profile' <<<"$cfg")" "build"
    assert_eq "${name} connector.json: rex-review egress_profile == review" \
        "$(jq -r '.pools[] | select(.template == "rex-review-wh") | .egress_profile' <<<"$cfg")" "review"
    assert_eq "${name} connector.json: rex-review affinity == none" \
        "$(jq -r '.pools[] | select(.template == "rex-review-wh") | .affinity' <<<"$cfg")" "none"
}

check_example_values "values-cloud-example" "$CLOUD_VALS"
check_example_values "values-mbp-kind" "$KIND_VALS" \
    --set controlUrl=https://studio.example.ts.net:7500

# Verify values-mbp-kind preserves explicit :dev tags.
kind_out="$TMP_DIR/values-mbp-kind.yaml"
if grep -Fq 'image: "wh-yard-connector:dev"' "$kind_out" \
    && grep -Fq 'image: "wh-sandbox-rex:dev"' "$kind_out" \
    && grep -Fq 'image: "wh-sandbox-worker:dev"' "$kind_out"; then
    pass "values-mbp-kind: preserves explicit :dev image tags"
else
    fail "values-mbp-kind: explicit :dev image tags were not preserved"
fi

# ---- 3. Yard 0.2 egressAuth.inject & per-pool egressInject ----------------------------
inject_out="$TMP_DIR/inject.yaml"
helm template wheelhouse-yard "$CHART" \
    -n wheelhouse-system \
    --set providerLabel=test-k8s \
    --set controlUrl=https://studio.example.ts.net:7500 \
    --set 'egressAuth.inject={anthropic,codex,google}' >"$inject_out"

inject_val="$(extract_yard_template "$inject_out" rex-wh | extract_egress_inject)"
assert_eq "egressAuth.inject: renders spec.egress.inject JSON array" \
    "$inject_val" '["anthropic","codex","google"]'

# Per-pool egressInject override & empty-list opt-out.
override_vals="$TMP_DIR/override-inject.yaml"
cat >"$override_vals" <<'YAML'
providerLabel: test-k8s
controlUrl: https://studio.example.ts.net:7500
egressAuth:
  inject: [anthropic, codex, google]
pools:
  - name: rex-one
    yardTemplate: rex-one-wh
    arch: amd64
    max: 2
    egressProfile: review
    egressInject: [anthropic]
    rexImage: { repository: ghcr.io/captjt/wh-sandbox-rex, tag: "" }
    workerImage: { repository: ghcr.io/captjt/wh-sandbox-worker, tag: "" }
  - name: rex-none
    yardTemplate: rex-none-wh
    arch: amd64
    max: 2
    egressProfile: review
    egressInject: []
    rexImage: { repository: ghcr.io/captjt/wh-sandbox-rex, tag: "" }
    workerImage: { repository: ghcr.io/captjt/wh-sandbox-worker, tag: "" }
YAML

override_out="$TMP_DIR/override-inject-out.yaml"
helm template wheelhouse-yard "$CHART" -n wheelhouse-system -f "$override_vals" >"$override_out"
assert_eq "per-pool egressInject: overrides global list" \
    "$(extract_yard_template "$override_out" rex-one-wh | extract_egress_inject)" '["anthropic"]'
assert_eq "per-pool egressInject: explicit [] omits inject field" \
    "$(extract_yard_template "$override_out" rex-none-wh | extract_egress_inject)" ""

assert_render_fails "invalid global egressAuth.inject fails render" "invalid egress inject provider" \
    --set 'egressAuth.inject={anthropic,bogus}'
assert_render_fails "duplicate global egressAuth.inject fails render" "duplicate egress inject provider" \
    --set 'egressAuth.inject={anthropic,anthropic}'
assert_render_fails "invalid per-pool egressInject fails render" "invalid egress inject provider" \
    --set 'pools[0].egressInject={openai}'
assert_render_fails "duplicate per-pool egressInject fails render" "duplicate egress inject provider" \
    --set 'pools[0].egressInject={codex,codex}'

# ---- 4. egressProfile validation, custom, extraEgressHosts, compat & AppVersion -------
assert_render_fails "invalid egressProfile fails render" "egressProfile must be review, build, or custom" \
    --set pools[0].egressProfile=turbo

custom_vals="$TMP_DIR/custom-egress.yaml"
cat >"$custom_vals" <<'YAML'
providerLabel: test-k8s
controlUrl: https://studio.example.ts.net:7500
connector:
  image:
    tag: ""
pools:
  - name: custom-exact
    yardTemplate: custom-exact-wh
    arch: amd64
    max: 1
    egressProfile: custom
    egressHosts:
      - api.anthropic.com
      - custom.internal.example
    rexImage: { repository: ghcr.io/captjt/wh-sandbox-rex, tag: "" }
    workerImage: { repository: ghcr.io/captjt/wh-sandbox-worker, tag: "" }
  - name: custom-empty
    yardTemplate: custom-empty-wh
    arch: amd64
    max: 1
    egressProfile: custom
    egressHosts: []
    rexImage: { repository: ghcr.io/captjt/wh-sandbox-rex, tag: "" }
    workerImage: { repository: ghcr.io/captjt/wh-sandbox-worker, tag: "" }
  - name: review-extra
    yardTemplate: review-extra-wh
    arch: amd64
    max: 1
    egressProfile: review
    extraEgressHosts:
      - api.anthropic.com
      - extra.corp.example
    rexImage: { repository: ghcr.io/captjt/wh-sandbox-rex, tag: "" }
    workerImage: { repository: ghcr.io/captjt/wh-sandbox-worker, tag: "" }
  - name: legacy-hosts
    yardTemplate: legacy-hosts-wh
    arch: amd64
    max: 1
    egressHosts:
      - api.anthropic.com
      - legacy.example.com
    rexImage: { repository: ghcr.io/captjt/wh-sandbox-rex, tag: "" }
    workerImage: { repository: ghcr.io/captjt/wh-sandbox-worker, tag: "" }
  - name: legacy-default
    yardTemplate: legacy-default-wh
    arch: amd64
    max: 1
    rexImage: { repository: ghcr.io/captjt/wh-sandbox-rex, tag: "" }
    workerImage: { repository: ghcr.io/captjt/wh-sandbox-worker, tag: "" }
YAML

custom_out="$TMP_DIR/custom-out.yaml"
helm template wheelhouse-yard "$CHART" -n wheelhouse-system -f "$custom_vals" >"$custom_out"
custom_cfg="$(extract_connector_json "$custom_out")"

custom_exact_hosts="$(extract_yard_template "$custom_out" custom-exact-wh | extract_egress_hosts)"
assert_eq "custom profile: renders exact egressHosts verbatim" \
    "$(tr '\n' ',' <<<"$custom_exact_hosts")" "api.anthropic.com,custom.internal.example,"
assert_eq "custom profile: connector.json egress_profile == custom" \
    "$(jq -r '.pools[] | select(.template == "custom-exact-wh") | .egress_profile' <<<"$custom_cfg")" "custom"

custom_empty_tpl="$(extract_yard_template "$custom_out" custom-empty-wh)"
custom_empty_hosts="$(printf '%s\n' "$custom_empty_tpl" | extract_egress_hosts)"
assert_eq "custom profile empty []: renders zero hosts" "$custom_empty_hosts" ""
if grep -Fq '    hosts: []' <<<"$custom_empty_tpl"; then
    pass "custom profile empty []: emits clean YAML hosts: []"
else
    fail "custom profile empty []: expected 'hosts: []'"
fi

review_extra_hosts="$(extract_yard_template "$custom_out" review-extra-wh | extract_egress_hosts)"
assert_eq "review + extraEgressHosts: deduplicates cleanly (8 hosts total)" \
    "$(printf '%s\n' "$review_extra_hosts" | grep -c .)" "8"
assert_has_host "review + extraEgressHosts: appends extra.corp.example" \
    "$review_extra_hosts" "extra.corp.example"

legacy_hosts="$(extract_yard_template "$custom_out" legacy-hosts-wh | extract_egress_hosts)"
assert_eq "backwards-compat: omitted egressProfile + egressHosts renders verbatim" \
    "$(tr '\n' ',' <<<"$legacy_hosts")" "api.anthropic.com,legacy.example.com,"
assert_eq "backwards-compat: legacy egressHosts sets egress_profile == custom" \
    "$(jq -r '.pools[] | select(.template == "legacy-hosts-wh") | .egress_profile' <<<"$custom_cfg")" "custom"

legacy_default_hosts="$(extract_yard_template "$custom_out" legacy-default-wh | extract_egress_hosts)"
assert_has_host "backwards-compat: omitted egressProfile & egressHosts falls back to build (github.com)" \
    "$legacy_default_hosts" "github.com"
assert_eq "backwards-compat: omitted egressProfile & egressHosts sets egress_profile == build" \
    "$(jq -r '.pools[] | select(.template == "legacy-default-wh") | .egress_profile' <<<"$custom_cfg")" "build"

# Empty image tag fallback to .Chart.AppVersion.
if grep -Fq "image: \"ghcr.io/captjt/wh-yard-connector:${APP_VERSION}\"" "$custom_out" \
    && grep -Fq "image: \"ghcr.io/captjt/wh-sandbox-rex:${APP_VERSION}\"" "$custom_out" \
    && grep -Fq "image: \"ghcr.io/captjt/wh-sandbox-worker:${APP_VERSION}\"" "$custom_out"; then
    pass "empty image tag: falls back cleanly to Chart.AppVersion (${APP_VERSION})"
else
    fail "empty image tag: did not fall back to Chart.AppVersion (${APP_VERSION})"
fi

# ---- 5. Yard 0.2 private_dirs (yard.persistWorkerState) --------------------------------
if ! grep -Fq 'private_dirs:' "$default_out"; then
    pass "default Yard 0.1 compat: private_dirs omitted when egressAuth.inject is empty"
else
    fail "default Yard 0.1 compat: unexpected private_dirs in default render"
fi

if grep -Fq 'private_dirs:' "$inject_out" \
    && grep -Fq 'path: /var/lib/wh-worker' "$inject_out" \
    && grep -Fq 'container: worker' "$inject_out"; then
    pass "Yard 0.2 egressAuth.inject: auto-enables private_dirs for /var/lib/wh-worker"
else
    fail "Yard 0.2 egressAuth.inject: missing private_dirs for /var/lib/wh-worker"
fi

explicit_true_out="$TMP_DIR/persist-true.yaml"
helm template wheelhouse-yard "$CHART" -n wheelhouse-system \
    --set providerLabel=test-k8s --set controlUrl=https://studio.example.ts.net:7500 \
    --set yard.persistWorkerState=true >"$explicit_true_out"
if grep -Fq 'private_dirs:' "$explicit_true_out" && grep -Fq 'path: /var/lib/wh-worker' "$explicit_true_out"; then
    pass "yard.persistWorkerState=true: emits private_dirs even without egressAuth.inject"
else
    fail "yard.persistWorkerState=true: did not emit private_dirs"
fi

explicit_false_out="$TMP_DIR/persist-false.yaml"
helm template wheelhouse-yard "$CHART" -n wheelhouse-system \
    --set providerLabel=test-k8s --set controlUrl=https://studio.example.ts.net:7500 \
    --set 'egressAuth.inject={anthropic}' --set yard.persistWorkerState=false >"$explicit_false_out"
if ! grep -Fq 'private_dirs:' "$explicit_false_out"; then
    pass "yard.persistWorkerState=false: explicitly omits private_dirs even with egressAuth.inject"
else
    fail "yard.persistWorkerState=false: unexpectedly emitted private_dirs"
fi

printf '\nSummary: %d passed, %d failed\n' "$passed" "$failed"
[[ "$failed" -eq 0 ]]
