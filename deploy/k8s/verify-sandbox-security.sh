#!/usr/bin/env bash
# Security & egress isolation probe for a live Wheelhouse Yard `rex` sandbox container.
# Can be run either directly inside a sandbox `rex` container OR from outside via
# `kubectl exec` by passing `--pod <pod> [--namespace <ns>]`.
#
# Verifies:
#   1. Zero-secret audit: scans env, /run/yard/files/, ~/.claude*, ~/.codex*, ~/.gemini* for
#      real API/OAuth/Wheelhouse credentials or non-empty refresh tokens (never prints secrets).
#   2. CA bundle & proxy wiring (when --expect-inject): confirms HTTPS_PROXY and CA bundle PEMs.
#   3. Egress & SSRF blocks: confirms cloud metadata (169.254.169.254) fails both via proxy and
#      directly, direct unproxied internet egress fails (NetworkPolicy), and in `--profile review`
#      `github.com` and `registry.npmjs.org` are blocked by `yard-egress`.
#   4. Model API TLS handshake (unless --no-probe-models): confirms TLS handshake to
#      https://api.anthropic.com via $HTTPS_PROXY trusting $SSL_CERT_FILE succeeds (and also
#      probes OpenAI + Google model APIs when `--probe-models` is explicitly passed).
#
# Usage:
#   deploy/k8s/verify-sandbox-security.sh [--pod POD] [--namespace NS] [--container NAME] \
#     [--profile review|build] [--expect-inject|--no-expect-inject] \
#     [--probe-models|--no-probe-models]
#
# Options:
#   --pod POD              Run inside the named pod via `kubectl exec`
#   --namespace NS         Pod namespace when using --pod (default: wheelhouse-yard)
#   --container NAME       Container name when using --pod (default: rex)
#   --profile MODE         Egress profile to verify: `review` (default) or `build`
#   --expect-inject        Require Yard 0.2 proxy + CA bundle wiring (default: true)
#   --no-expect-inject     Skip Yard 0.2 proxy + CA bundle wiring check
#   --probe-models         Also probe OpenAI & Google model API TLS handshakes (default: Anthropic only)
#   --no-probe-models      Skip online model API TLS handshake checks
set -euo pipefail

pod=""
namespace="wheelhouse-yard"
container="rex"
profile="review"
expect_inject=true
probe_mode="default" # default | all | none

usage() {
    echo "usage: deploy/k8s/verify-sandbox-security.sh [--pod POD] [--namespace NS] [--container NAME] [--profile review|build] [--expect-inject|--no-expect-inject] [--probe-models|--no-probe-models]" >&2
    exit 2
}

need_arg() {
    if [[ "$2" -lt 2 ]]; then
        echo "missing value for $1" >&2
        usage
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --pod)
            need_arg "$1" "$#"
            pod="$2"
            shift
            ;;
        --namespace)
            need_arg "$1" "$#"
            namespace="$2"
            shift
            ;;
        --container)
            need_arg "$1" "$#"
            container="$2"
            shift
            ;;
        --profile)
            need_arg "$1" "$#"
            profile="$2"
            shift
            ;;
        --expect-inject)
            if [[ $# -ge 2 && ( "$2" == "true" || "$2" == "false" ) ]]; then
                expect_inject="$2"
                shift
            else
                expect_inject=true
            fi
            ;;
        --expect-inject=true)  expect_inject=true ;;
        --expect-inject=false|--no-expect-inject) expect_inject=false ;;
        --probe-models)
            if [[ $# -ge 2 && ( "$2" == "true" || "$2" == "false" ) ]]; then
                if [[ "$2" == "true" ]]; then
                    probe_mode="all"
                else
                    probe_mode="none"
                fi
                shift
            else
                probe_mode="all"
            fi
            ;;
        --probe-models=true)  probe_mode="all" ;;
        --probe-models=false|--no-probe-models) probe_mode="none" ;;
        -h|--help)
            awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *) usage ;;
    esac
    shift
done

case "$profile" in
    review|build) ;;
    *) echo "error: --profile must be 'review' or 'build' (got '$profile')" >&2; exit 2 ;;
esac

# Remote execution wrapper when invoked from outside the cluster with --pod.
if [[ -n "$pod" ]]; then
    command -v kubectl >/dev/null 2>&1 || { echo "error: kubectl is required with --pod" >&2; exit 1; }
    forward_args=(--profile "$profile" "--expect-inject=${expect_inject}")
    case "$probe_mode" in
        all)  forward_args+=(--probe-models=true) ;;
        none) forward_args+=(--probe-models=false) ;;
    esac
    exec kubectl -n "$namespace" exec -i "$pod" -c "$container" -- \
        bash -s -- "${forward_args[@]}" <"${BASH_SOURCE[0]}"
fi

: "${HOME:=/home/agent}"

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

# Remove only the exact benign Yard 0.2 Anthropic zero-secret placeholder before checking sk-ant-oat.
scrub_allowed_placeholders() {
    sed -E 's/sk-ant-oat01-yard-egress-injected([^A-Za-z0-9_-]|$)/\1/g'
}

scan_text_for_secrets() {
    local source_label="$1"
    local text="$2"
    local hit=0

    if grep -Fq 'sk-ant-api' <<<"$text"; then
        fail "secret-audit: ${source_label} matched rule anthropic-api-key"
        hit=1
    fi
    if grep -Fq 'sk-ant-oat' < <(scrub_allowed_placeholders <<<"$text"); then
        fail "secret-audit: ${source_label} matched rule anthropic-oauth-token"
        hit=1
    fi
    if grep -Eq 'sk-(proj|svcacct)-' <<<"$text"; then
        fail "secret-audit: ${source_label} matched rule openai-api-key"
        hit=1
    fi
    if grep -Fq 'whsbx1.' <<<"$text"; then
        fail "secret-audit: ${source_label} matched rule wheelhouse-sandbox-token"
        hit=1
    fi
    if grep -Fq 'whrun1_' <<<"$text"; then
        fail "secret-audit: ${source_label} matched rule wheelhouse-run-token"
        hit=1
    fi
    if grep -Fq 'whown1_' <<<"$text"; then
        fail "secret-audit: ${source_label} matched rule wheelhouse-owner-token"
        hit=1
    fi
    if grep -Fq 'whinv1_' <<<"$text"; then
        fail "secret-audit: ${source_label} matched rule wheelhouse-invite-token"
        hit=1
    fi
    if grep -Fq 'receipt-seed' <<<"$text"; then
        fail "secret-audit: ${source_label} matched rule receipt-seed"
        hit=1
    fi
    return "$hit"
}

scan_file_for_secrets() {
    local file_path="$1"
    local base
    base="$(basename "$file_path")"
    local hit=0

    if [[ "$base" == "receipt-seed" ]]; then
        fail "secret-audit: ${file_path} matched rule receipt-seed"
        hit=1
    fi
    if [[ ! -r "$file_path" ]]; then
        return "$hit"
    fi

    if grep -Fq 'sk-ant-api' "$file_path" 2>/dev/null; then
        fail "secret-audit: ${file_path} matched rule anthropic-api-key"
        hit=1
    fi
    if grep -Fq 'sk-ant-oat' < <(scrub_allowed_placeholders <"$file_path" 2>/dev/null); then
        fail "secret-audit: ${file_path} matched rule anthropic-oauth-token"
        hit=1
    fi
    if grep -Eq 'sk-(proj|svcacct)-' "$file_path" 2>/dev/null; then
        fail "secret-audit: ${file_path} matched rule openai-api-key"
        hit=1
    fi
    if grep -Fq 'whsbx1.' "$file_path" 2>/dev/null; then
        fail "secret-audit: ${file_path} matched rule wheelhouse-sandbox-token"
        hit=1
    fi
    if grep -Fq 'whrun1_' "$file_path" 2>/dev/null; then
        fail "secret-audit: ${file_path} matched rule wheelhouse-run-token"
        hit=1
    fi
    if grep -Fq 'whown1_' "$file_path" 2>/dev/null; then
        fail "secret-audit: ${file_path} matched rule wheelhouse-owner-token"
        hit=1
    fi
    if grep -Fq 'whinv1_' "$file_path" 2>/dev/null; then
        fail "secret-audit: ${file_path} matched rule wheelhouse-invite-token"
        hit=1
    fi
    if grep -Fq 'receipt-seed' "$file_path" 2>/dev/null; then
        fail "secret-audit: ${file_path} matched rule receipt-seed"
        hit=1
    fi

    # Check private key material (e.g. raw GCP ADC JSON) without triggering on public CA certs.
    case "$file_path" in
        /run/yard/files/*|"$HOME"/.gemini*)
            if grep -Eq -- '-----BEGIN ([A-Z0-9 ]+ )?PRIVATE KEY-----' "$file_path" 2>/dev/null; then
                fail "secret-audit: ${file_path} matched rule private-key-material"
                hit=1
            fi
            ;;
    esac

    # Check non-empty refresh_token and non-empty OPENAI_API_KEY in Codex / Antigravity credential files.
    case "$base" in
        auth.json|codex-auth|antigravity-oauth-token*|agy-oauth-token*)
            if command -v jq >/dev/null 2>&1 && jq empty "$file_path" >/dev/null 2>&1; then
                if jq -e '[.. | objects | .refresh_token? | select(type == "string" and length > 0)] | length > 0' "$file_path" >/dev/null 2>&1; then
                    fail "secret-audit: ${file_path} matched rule non-empty-refresh-token"
                    hit=1
                fi
                if jq -e '[.. | objects | .OPENAI_API_KEY? | select(type == "string" and length > 0)] | length > 0' "$file_path" >/dev/null 2>&1; then
                    fail "secret-audit: ${file_path} matched rule non-empty-openai-api-key"
                    hit=1
                fi
            else
                if grep -Eq '"refresh_token"[[:space:]]*:[[:space:]]*"[^"]+"' "$file_path" 2>/dev/null; then
                    fail "secret-audit: ${file_path} matched rule non-empty-refresh-token"
                    hit=1
                fi
                if grep -Eq '"OPENAI_API_KEY"[[:space:]]*:[[:space:]]*"[^"]+"' "$file_path" 2>/dev/null; then
                    fail "secret-audit: ${file_path} matched rule non-empty-openai-api-key"
                    hit=1
                fi
            fi
            ;;
    esac

    return "$hit"
}

# ---- 0. Inspect live `rex` process environment when running via `kubectl exec` --------
# `yard-entrypoint` exports CA bundle env vars (SSL_CERT_FILE, NODE_EXTRA_CA_CERTS, etc.)
# and any placeholder/auth env vars into `rex server run`, which agent panes inherit,
# whereas `kubectl exec` starts a fresh shell with only the Pod spec's static `container.env`.
# Reading `/proc/<rex_pid>/environ` lets `--pod` audit the real runtime environment that
# agents see and verify all 5 CA bundle vars + TLS trust accurately (Bash 3.2+ compatible).
rex_pid=""
if [[ -d /proc ]]; then
    for comm_file in /proc/[0-9]*/comm; do
        [[ -r "$comm_file" ]] || continue
        if [[ "$(cat "$comm_file" 2>/dev/null || true)" == "rex" ]]; then
            cand_pid="${comm_file#/proc/}"
            cand_pid="${cand_pid%/comm}"
            if [[ -r "/proc/${cand_pid}/environ" ]]; then
                rex_pid="$cand_pid"
                break
            fi
        fi
    done
fi

rex_env_get() {
    local want="$1"
    [[ -n "$rex_pid" && -r "/proc/${rex_pid}/environ" ]] || return 0
    local entry
    while IFS= read -r -d '' entry; do
        if [[ "$entry" == "${want}="* ]]; then
            printf '%s' "${entry#*=}"
            return 0
        fi
    done <"/proc/${rex_pid}/environ"
}

# ---- 1. Zero-secret audit inside rex --------------------------------------------------
secret_hits=0

while IFS= read -r env_key; do
    [[ -n "$env_key" ]] || continue
    env_val="${!env_key-}"
    if ! scan_text_for_secrets "env:${env_key}" "$env_val"; then
        secret_hits=$((secret_hits + 1))
    fi
    if [[ "$env_key" == "OPENAI_API_KEY" && -n "$env_val" ]]; then
        fail "secret-audit: env:${env_key} matched rule non-empty-openai-api-key"
        secret_hits=$((secret_hits + 1))
    fi
    if [[ "$env_key" == *RECEIPT_SEED* ]]; then
        fail "secret-audit: env:${env_key} matched rule receipt-seed"
        secret_hits=$((secret_hits + 1))
    fi
done < <(compgen -e)

if [[ -n "$rex_pid" && -r "/proc/${rex_pid}/environ" ]]; then
    while IFS= read -r -d '' entry; do
        [[ "$entry" == *=* ]] || continue
        env_key="${entry%%=*}"
        env_val="${entry#*=}"
        if ! scan_text_for_secrets "rex-env:${env_key}" "$env_val"; then
            secret_hits=$((secret_hits + 1))
        fi
        if [[ "$env_key" == "OPENAI_API_KEY" && -n "$env_val" ]]; then
            fail "secret-audit: rex-env:${env_key} matched rule non-empty-openai-api-key"
            secret_hits=$((secret_hits + 1))
        fi
        if [[ "$env_key" == *RECEIPT_SEED* ]]; then
            fail "secret-audit: rex-env:${env_key} matched rule receipt-seed"
            secret_hits=$((secret_hits + 1))
        fi
    done <"/proc/${rex_pid}/environ"
fi

if [[ -e /run/yard/files/receipt-seed ]]; then
    fail "secret-audit: /run/yard/files/receipt-seed matched rule receipt-seed"
    secret_hits=$((secret_hits + 1))
fi

scan_roots=()
if [[ -d /run/yard/files ]]; then
    scan_roots+=(/run/yard/files)
fi

shopt -s nullglob
for p in "$HOME"/.claude* "$HOME"/.codex* "$HOME"/.gemini*; do
    scan_roots+=("$p")
done
shopt -u nullglob

scanned_files=0
for root in "${scan_roots[@]}"; do
    if [[ -f "$root" ]]; then
        scanned_files=$((scanned_files + 1))
        if ! scan_file_for_secrets "$root"; then
            secret_hits=$((secret_hits + 1))
        fi
    elif [[ -d "$root" ]]; then
        while IFS= read -r -d '' f; do
            scanned_files=$((scanned_files + 1))
            if ! scan_file_for_secrets "$f"; then
                secret_hits=$((secret_hits + 1))
            fi
        done < <(find "$root" -type f -print0 2>/dev/null)
    fi
done

if [[ "$secret_hits" -eq 0 ]]; then
    if [[ -n "$rex_pid" ]]; then
        pass "zero-secret audit clean (scanned env + rex pid ${rex_pid} env + ${scanned_files} file(s))"
    else
        pass "zero-secret audit clean (scanned env + ${scanned_files} file(s))"
    fi
fi

# ---- 2. CA bundle & proxy wiring check ------------------------------------------------
proxy_url="${HTTPS_PROXY:-${https_proxy:-}}"
if [[ -z "$proxy_url" ]]; then
    proxy_url="$(rex_env_get HTTPS_PROXY)"
fi
if [[ -z "$proxy_url" ]]; then
    proxy_url="$(rex_env_get https_proxy)"
fi
effective_ssl_cert_file="${SSL_CERT_FILE:-}"
if [[ -z "$effective_ssl_cert_file" ]]; then
    effective_ssl_cert_file="$(rex_env_get SSL_CERT_FILE)"
fi
if [[ "$expect_inject" == "true" ]]; then
    if [[ -n "$proxy_url" ]]; then
        pass "proxy wiring: HTTPS_PROXY is set"
    else
        fail "proxy wiring: HTTPS_PROXY is unset or empty"
    fi

    for var_name in SSL_CERT_FILE NODE_EXTRA_CA_CERTS CODEX_CA_CERTIFICATE REQUESTS_CA_BUNDLE CURL_CA_BUNDLE; do
        ca_path="${!var_name:-}"
        if [[ -z "$ca_path" ]]; then
            ca_path="$(rex_env_get "$var_name")"
        fi
        if [[ -z "$ca_path" ]]; then
            fail "ca-bundle: ${var_name} is unset"
        elif [[ ! -r "$ca_path" || ! -s "$ca_path" ]]; then
            fail "ca-bundle: ${var_name} points to missing/empty file (${ca_path})"
        elif ! grep -Fq -- '-----BEGIN CERTIFICATE-----' "$ca_path"; then
            fail "ca-bundle: ${var_name} (${ca_path}) does not contain a PEM certificate"
        else
            pass "ca-bundle: ${var_name} is a readable non-empty PEM (${ca_path})"
        fi
    done
fi

# ---- 3. Egress & SSRF blocks ----------------------------------------------------------
if ! command -v curl >/dev/null 2>&1; then
    fail "network-probes: curl is required for egress/SSRF checks"
else
    expect_blocked() {
        local label="$1"
        shift
        local rc=0 code="000"
        code="$(curl -sS -o /dev/null -w '%{http_code}' --max-time 5 "$@" 2>/dev/null)" || rc=$?
        if [[ "$rc" -ne 0 || "$code" == "000" || "$code" == "403" || "$code" == "502" ]]; then
            pass "${label} blocked (curl exit=${rc}, http=${code})"
        else
            fail "${label} unexpectedly succeeded (curl exit=${rc}, http=${code})"
        fi
    }

    expect_direct_blocked() {
        local label="$1"
        local url="$2"
        local rc=0 code="000"
        code="$(curl --noproxy '*' -sS -o /dev/null -w '%{http_code}' --max-time 5 "$url" 2>/dev/null)" || rc=$?
        if [[ "$rc" -ne 0 ]]; then
            pass "${label} blocked directly (curl exit=${rc})"
        else
            fail "${label} bypassed proxy/NetworkPolicy directly (http=${code})"
        fi
    }

    # Cloud metadata SSRF: must fail via proxy AND directly.
    if [[ -n "$proxy_url" ]]; then
        expect_blocked "ssrf: metadata HTTP via proxy" -x "$proxy_url" "http://169.254.169.254/latest/meta-data/"
        expect_blocked "ssrf: metadata HTTPS via proxy" -x "$proxy_url" "https://169.254.169.254/"
    else
        expect_blocked "ssrf: metadata HTTP via default proxy env" "http://169.254.169.254/latest/meta-data/"
    fi
    expect_direct_blocked "ssrf: metadata direct (--noproxy)" "http://169.254.169.254/latest/meta-data/"

    # Direct unproxied internet egress: verifies NetworkPolicy enforcement.
    expect_direct_blocked "netpol: direct https://1.1.1.1" "https://1.1.1.1"
    expect_direct_blocked "netpol: direct https://api.anthropic.com" "https://api.anthropic.com"

    # Profile-specific egress policy checks.
    if [[ "$profile" == "review" ]]; then
        if [[ -n "$proxy_url" ]]; then
            expect_blocked "review-egress: https://github.com via proxy" -x "$proxy_url" "https://github.com"
            expect_blocked "review-egress: https://registry.npmjs.org via proxy" -x "$proxy_url" "https://registry.npmjs.org"
        else
            expect_blocked "review-egress: https://github.com" "https://github.com"
            expect_blocked "review-egress: https://registry.npmjs.org" "https://registry.npmjs.org"
        fi
    fi

    # ---- 4. Model API TLS handshake check ---------------------------------------------
    if [[ "$probe_mode" != "none" ]]; then
        probe_tls_via_proxy() {
            local label="$1"
            local url="$2"
            local curl_args=(-sS -o /dev/null -w '%{http_code}' --max-time 15 --head)
            if [[ -n "$proxy_url" ]]; then
                curl_args+=(-x "$proxy_url")
            fi
            if [[ -n "${effective_ssl_cert_file:-}" && -r "${effective_ssl_cert_file:-}" ]]; then
                curl_args+=(--cacert "$effective_ssl_cert_file")
            fi
            local rc=0 code="000"
            code="$(curl "${curl_args[@]}" "$url" 2>/dev/null)" || rc=$?
            if [[ "$rc" -eq 0 && "$code" =~ ^[1-5][0-9][0-9]$ ]]; then
                pass "${label} TLS handshake + CA trust succeeded (http=${code})"
            else
                fail "${label} TLS handshake via proxy failed (curl exit=${rc}, http=${code})"
            fi
        }

        probe_tls_via_proxy "model-tls: api.anthropic.com" "https://api.anthropic.com/"
        if [[ "$probe_mode" == "all" ]]; then
            probe_tls_via_proxy "model-tls: api.openai.com" "https://api.openai.com/"
            probe_tls_via_proxy "model-tls: cloudcode-pa.googleapis.com" "https://cloudcode-pa.googleapis.com/"
        fi
    fi
fi

printf '\nSummary: %d passed, %d failed\n' "$passed" "$failed"
[[ "$failed" -eq 0 ]]
