#!/usr/bin/env bash
# Interactively create Kubernetes Secrets for native Claude Pro/Max, Codex ChatGPT Plus/Pro,
# and Antigravity (Google AI Pro/Ultra/Workspace / GCP ADC) subscriptions in ANY Kubernetes
# cluster (`mbp` kind, GKE, EKS, k3s, etc.).
#
# Supports two modes:
#   - `--mode direct` (default, Yard 0.1 backwards-compatible): creates Secrets in
#     `wheelhouse-system` for legacy connector-mounted `/run/yard/files/` slots.
#   - `--mode yard-egress` (Yard 0.2+ zero-secret mode): creates Secrets in `yard-system`
#     matching Yard 0.2's `egress.auth.*SecretName` schema so real credentials stay in
#     `yard-egress` and never enter sandbox containers.
#
# Secrets are read from files or interactive hidden prompts / one-shot sign-in containers,
# uploaded straight to Kubernetes via `kubectl create secret`, and shredded locally.
# Nothing is ever printed to stdout, passed in argv, or written to git.
#
# Usage:
#   KUBECONFIG=.kube/wh-yard-kind.config deploy/k8s/create-auth-secrets.sh \
#     [--mode direct|yard-egress] [--namespace NS] [--claude] [--claude-api-key] \
#     [--codex] [--agy] [--agy-adc PATH] [--all]
#
# Options:
#   --mode MODE      Secret schema: `direct` (default) or `yard-egress` (Yard 0.2 zero-secret)
#   --namespace NS   Target namespace (default: `wheelhouse-system` for direct, `yard-system` for yard-egress)
#   --claude         Claude subscription/API auth:
#                      - direct: Secret `wh-yard-claude-auth` (key `oauth-token`)
#                      - yard-egress: Secret `wh-egress-anthropic` (auto-detects `sk-ant-oat*` -> `oauth-token`, else `api-key`)
#   --claude-api-key Explicit Anthropic API key prompt (`wh-egress-anthropic` key `api-key` in yard-egress,
#                    or `wh-yard-anthropic-api-key` key `token` in direct mode)
#   --codex          Codex auth via dedicated `codex login --device-auth` (key `auth.json` in
#                    `wh-yard-codex-auth` or `wh-egress-codex`)
#   --agy            Antigravity auth via headless Linux `agy login --no-browser` (`wh-yard-agy-auth`
#                    or `wh-egress-google`, key `oauth-token-unified`[, `oauth-token`])
#   --agy-adc PATH   Upload a GCP ADC JSON file as key `adc.json` (`wh-yard-agy-adc` or `wh-egress-google-adc`)
#   --rex-image IMG  Container image used by `--agy` for Linux headless login (default: wh-sandbox-rex:dev)
#   --all            Configure Claude, Codex, and Antigravity (--claude --codex --agy)
set -euo pipefail

MODE="direct"
NS=""
ns_explicit=false
REX_IMAGE="wh-sandbox-rex:dev"
do_claude=false
do_claude_api_key=false
do_codex=false
do_agy=false
agy_adc_path=""

need_arg() {
    if [[ "$2" -lt 2 ]]; then
        echo "missing value for $1" >&2
        exit 2
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --mode)
            need_arg "$1" "$#"
            MODE="$2"
            shift
            ;;
        --namespace)
            need_arg "$1" "$#"
            NS="$2"
            ns_explicit=true
            shift
            ;;
        --rex-image)
            need_arg "$1" "$#"
            REX_IMAGE="$2"
            shift
            ;;
        --agy-adc)
            need_arg "$1" "$#"
            agy_adc_path="$2"
            shift
            ;;
        --claude)         do_claude=true ;;
        --claude-api-key) do_claude_api_key=true ;;
        --codex)          do_codex=true ;;
        --agy)            do_agy=true ;;
        --all)            do_claude=true; do_codex=true; do_agy=true ;;
        -h|--help)
            awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done

case "$MODE" in
    direct|yard-egress) ;;
    *) echo "error: --mode must be 'direct' or 'yard-egress' (got '$MODE')" >&2; exit 2 ;;
esac

if ! $ns_explicit; then
    if [[ "$MODE" == "yard-egress" ]]; then
        NS="yard-system"
    else
        NS="wheelhouse-system"
    fi
fi

if ! $do_claude && ! $do_claude_api_key && ! $do_codex && ! $do_agy && [[ -z "$agy_adc_path" ]]; then
    echo "Specify at least one of --claude, --claude-api-key, --codex, --agy, --agy-adc, or --all (see --help)." >&2
    exit 2
fi

if [[ -n "$agy_adc_path" && ( ! -r "$agy_adc_path" || ! -s "$agy_adc_path" ) ]]; then
    echo "error: --agy-adc file '$agy_adc_path' does not exist, is unreadable, or is empty" >&2
    exit 1
fi

command -v kubectl >/dev/null 2>&1 || { echo "kubectl is required" >&2; exit 1; }
kubectl create namespace "$NS" --dry-run=client -o yaml | kubectl apply -f - >/dev/null

tmpd=$(mktemp -d)
chmod 0700 "$tmpd"
login_pod=""
cleanup() {
    if [[ -n "$login_pod" ]]; then
        kubectl -n "$NS" delete pod "$login_pod" --ignore-not-found --wait=false >/dev/null 2>&1 || true
    fi
    rm -rf "$tmpd"
}
trap cleanup EXIT

upsert_secret() {
    local name="$1"; shift
    kubectl -n "$NS" create secret generic "$name" "$@" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
    echo "updated Secret ${NS}/${name}"
}

start_login_pod() {
    if [[ -n "$login_pod" ]]; then
        return 0
    fi
    login_pod="wh-auth-login-$$"
    echo "Starting ephemeral in-cluster login pod ${NS}/${login_pod} (RAM-only /work, auto-deleted on exit)..."
    kubectl -n "$NS" apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata:
  name: ${login_pod}
  namespace: ${NS}
spec:
  restartPolicy: Never
  automountServiceAccountToken: false
  securityContext:
    runAsNonRoot: true
    runAsUser: 1000
    runAsGroup: 1000
    fsGroup: 1000
  containers:
    - name: login
      image: ${REX_IMAGE}
      command: ["sleep", "600"]
      env:
        - { name: HOME, value: /work }
      securityContext:
        allowPrivilegeEscalation: false
        capabilities:
          drop: ["ALL"]
      volumeMounts:
        - name: work
          mountPath: /work
  volumes:
    - name: work
      emptyDir:
        medium: Memory
        sizeLimit: 32Mi
YAML
    kubectl -n "$NS" wait --for=condition=Ready "pod/${login_pod}" --timeout=180s >/dev/null
}

read_hidden_token() {
    local prompt="$1"
    local out_file="$2"
    local raw_tok=""
    printf "%s" "$prompt" >&2
    IFS= read -r -s raw_tok
    echo "" >&2
    raw_tok=$(printf '%s' "$raw_tok" | tr -d '\r\n[:space:]')
    if [[ -z "$raw_tok" ]]; then
        echo "error: empty token" >&2
        exit 1
    fi
    (umask 077 && printf '%s\n' "$raw_tok" >"$out_file")
    unset raw_tok
}

if [[ "$MODE" == "yard-egress" ]]; then
    if $do_claude || $do_claude_api_key; then
        echo ""
        echo "=== Anthropic Credentials for Yard 0.2 yard-egress (wh-egress-anthropic) ==="
        anthropic_args=()
        if $do_claude; then
            echo "Paste a Claude Pro/Max 'claude setup-token' (sk-ant-oat01-...) OR an Anthropic API key (sk-ant-api03-...)."
            read_hidden_token "Paste Anthropic token/key (hidden input) and press Enter: " "$tmpd/claude-tok"
            if grep -q '^sk-ant-oat' "$tmpd/claude-tok"; then
                mv "$tmpd/claude-tok" "$tmpd/oauth-token"
                anthropic_args+=(--from-file=oauth-token="$tmpd/oauth-token")
            else
                mv "$tmpd/claude-tok" "$tmpd/api-key"
                anthropic_args+=(--from-file=api-key="$tmpd/api-key")
            fi
        fi
        if $do_claude_api_key; then
            read_hidden_token "Paste Anthropic API key (hidden input) and press Enter: " "$tmpd/api-key"
            if [[ ! -f "$tmpd/oauth-token" ]]; then
                anthropic_args=(--from-file=api-key="$tmpd/api-key")
            else
                anthropic_args=(--from-file=oauth-token="$tmpd/oauth-token" --from-file=api-key="$tmpd/api-key")
            fi
        fi
        upsert_secret wh-egress-anthropic "${anthropic_args[@]}"
        rm -f "$tmpd/oauth-token" "$tmpd/api-key" "$tmpd/claude-tok"
    fi
else
    if $do_claude; then
        echo ""
        echo "=== Claude Pro / Max Subscription (wh-yard-claude-auth) ==="
        echo "Run 'claude setup-token' on a Mac with a browser to generate a 1-year sk-ant-oat01-... token."
        read_hidden_token "Paste sk-ant-oat01-... token (hidden input) and press Enter: " "$tmpd/oauth-token"
        upsert_secret wh-yard-claude-auth --from-file=oauth-token="$tmpd/oauth-token"
        rm -f "$tmpd/oauth-token"
    fi
    if $do_claude_api_key; then
        echo ""
        echo "=== Anthropic API Key (wh-yard-anthropic-api-key) ==="
        read_hidden_token "Paste Anthropic API key (hidden input) and press Enter: " "$tmpd/token"
        upsert_secret wh-yard-anthropic-api-key --from-file=token="$tmpd/token"
        rm -f "$tmpd/token"
    fi
fi

if $do_codex; then
    codex_secret="wh-yard-codex-auth"
    if [[ "$MODE" == "yard-egress" ]]; then
        codex_secret="wh-egress-codex"
    fi
    echo ""
    echo "=== Codex ChatGPT Plus / Pro Subscription (${codex_secret}) ==="
    if [[ "$MODE" == "yard-egress" ]]; then
        echo "Starting a dedicated 'codex login --device-auth' session for Yard 0.2 yard-egress"
        echo "(never sharing your Mac's ~/.codex/auth.json). yard-egress owns & rotates its refresh"
        echo "token and injects access tokens at the proxy so sandboxes hold zero Codex secrets."
    else
        echo "Starting a dedicated 'codex login --device-auth' session for this cluster (never sharing"
        echo "your Mac's ~/.codex/auth.json). The single-leader connector owns and rotates its refresh"
        echo "token on its PVC and injects stripped access-only auth.json files into sandboxes."
    fi
    codex_home="$tmpd/codex-home"
    mkdir -p "$codex_home"
    chmod 0700 "$codex_home"
    codex_file="$codex_home/auth.json"
    if command -v codex >/dev/null 2>&1; then
        CODEX_HOME="$codex_home" codex -c 'cli_auth_credentials_store="file"' login --device-auth
    elif command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
        docker run --rm -it \
            --user "$(id -u):$(id -g)" \
            --entrypoint /usr/local/bin/codex \
            -e HOME=/work \
            -e CODEX_HOME=/work \
            -v "$codex_home:/work" \
            "$REX_IMAGE" \
            -c 'cli_auth_credentials_store="file"' login --device-auth
    else
        start_login_pod
        kubectl -n "$NS" exec -it "$login_pod" -- env HOME=/work CODEX_HOME=/work/codex /usr/local/bin/codex -c 'cli_auth_credentials_store="file"' login --device-auth
        (umask 077 && kubectl -n "$NS" exec "$login_pod" -- cat /work/codex/auth.json >"$codex_file")
    fi
    if [[ ! -s "$codex_file" ]]; then
        echo "error: codex did not write ${codex_file}; login may have been canceled" >&2
        exit 1
    fi
    upsert_secret "$codex_secret" --from-file=auth.json="$codex_file"
    rm -rf "$codex_home"
fi

if $do_agy; then
    agy_secret="wh-yard-agy-auth"
    if [[ "$MODE" == "yard-egress" ]]; then
        agy_secret="wh-egress-google"
    fi
    echo ""
    echo "=== Antigravity (agy) Google Subscription (${agy_secret}) ==="
    echo "Running Linux 'agy login --no-browser' so the Linux file-based OAuth token is written"
    echo "cleanly (macOS stores agy tokens in Apple Keychain)."
    agy_home="$tmpd/agy-home"
    mkdir -p "$agy_home/.gemini/antigravity-cli"
    chmod 0700 "$agy_home" "$agy_home/.gemini" "$agy_home/.gemini/antigravity-cli"
    tok_unified="$agy_home/.gemini/antigravity-cli/antigravity-oauth-token-unified"
    tok_legacy="$agy_home/.gemini/antigravity-cli/antigravity-oauth-token"
    sess_file="$agy_home/.gemini/antigravity-cli/antigravity-oauth-token-unified-session"
    if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
        docker run --rm -it \
            --user "$(id -u):$(id -g)" \
            --entrypoint /usr/local/bin/agy \
            -e HOME=/work \
            -v "$agy_home:/work" \
            "$REX_IMAGE" \
            login --no-browser
    else
        start_login_pod
        kubectl -n "$NS" exec -it "$login_pod" -- sh -ec 'mkdir -p /work/.gemini/antigravity-cli && exec /usr/local/bin/agy login --no-browser'
        (umask 077 && kubectl -n "$NS" exec "$login_pod" -- sh -c 'test -s /work/.gemini/antigravity-cli/antigravity-oauth-token-unified && cat /work/.gemini/antigravity-cli/antigravity-oauth-token-unified' >"$tok_unified" 2>/dev/null || true)
        (umask 077 && kubectl -n "$NS" exec "$login_pod" -- sh -c 'test -s /work/.gemini/antigravity-cli/antigravity-oauth-token && cat /work/.gemini/antigravity-cli/antigravity-oauth-token' >"$tok_legacy" 2>/dev/null || true)
        (umask 077 && kubectl -n "$NS" exec "$login_pod" -- sh -c 'if [ -e /work/.gemini/antigravity-cli/antigravity-oauth-token-unified-session ]; then if [ -s /work/.gemini/antigravity-cli/antigravity-oauth-token-unified-session ]; then cat /work/.gemini/antigravity-cli/antigravity-oauth-token-unified-session; else printf "1\n"; fi; fi' >"$sess_file" 2>/dev/null || true)
    fi
    if [[ ! -s "$tok_unified" && ! -s "$tok_legacy" ]]; then
        echo "error: agy did not write antigravity-oauth-token-unified or antigravity-oauth-token; login may have been canceled" >&2
        if [[ -n "$login_pod" ]]; then
            echo "files found under /work/.gemini/antigravity-cli:" >&2
            kubectl -n "$NS" exec "$login_pod" -- ls -la /work/.gemini/antigravity-cli >&2 || true
        else
            echo "files found under ${agy_home}/.gemini/antigravity-cli:" >&2
            ls -la "$agy_home/.gemini/antigravity-cli" >&2 || true
        fi
        exit 1
    fi
    args=()
    if [[ -s "$tok_unified" ]]; then
        args+=(--from-file=oauth-token-unified="$tok_unified")
    elif [[ "$MODE" == "yard-egress" && -s "$tok_legacy" ]]; then
        # Yard 0.2 yard-egress reads `/run/yard-egress/google/oauth-token-unified`.
        args+=(--from-file=oauth-token-unified="$tok_legacy")
    fi
    if [[ -s "$tok_legacy" ]]; then
        args+=(--from-file=oauth-token="$tok_legacy")
    fi
    if [[ "$MODE" == "direct" && -e "$sess_file" ]]; then
        if [[ ! -s "$sess_file" ]]; then
            (umask 077 && printf '1\n' >"$sess_file")
        fi
        args+=(--from-file=oauth-session="$sess_file")
    fi
    upsert_secret "$agy_secret" "${args[@]}"
    rm -rf "$agy_home"
fi

if [[ -n "$agy_adc_path" ]]; then
    adc_secret="wh-yard-agy-adc"
    if [[ "$MODE" == "yard-egress" ]]; then
        adc_secret="wh-egress-google-adc"
    fi
    echo ""
    echo "=== Google Cloud ADC JSON (${adc_secret}) ==="
    upsert_secret "$adc_secret" --from-file=adc.json="$agy_adc_path"
fi

echo ""
if [[ "$MODE" == "yard-egress" ]]; then
    inject_list=()
    if $do_claude || $do_claude_api_key; then
        inject_list+=("anthropic")
    fi
    if $do_codex; then
        inject_list+=("codex")
    fi
    if $do_agy || [[ -n "$agy_adc_path" ]]; then
        inject_list+=("google")
    fi
    inject_csv="$(IFS=,; printf '%s' "${inject_list[*]}")"

    echo "Done. Enable these in Yard 0.2 Helm values (namespace ${NS}):"
    if $do_claude || $do_claude_api_key; then
        echo "  --set egress.auth.anthropicSecretName=wh-egress-anthropic"
    fi
    if $do_codex; then
        echo "  --set egress.auth.codexSecretName=wh-egress-codex"
    fi
    if $do_agy; then
        echo "  --set egress.auth.googleSecretName=wh-egress-google"
    fi
    if [[ -n "$agy_adc_path" ]]; then
        echo "  --set egress.auth.googleAdcSecretName=wh-egress-google-adc"
    fi
    echo ""
    echo "And enable zero-secret injection in Wheelhouse Yard Helm values (leave agentAuth.* empty):"
    echo "  --set 'egressAuth.inject={${inject_csv}}'"
else
    echo "Done. Enable these in Helm values (or --set):"
    $do_claude         && echo "  --set agentAuth.claudeOauthSecretName=wh-yard-claude-auth"
    $do_claude_api_key && echo "  --set agentAuth.anthropicApiKeySecretName=wh-yard-anthropic-api-key"
    $do_codex          && echo "  --set agentAuth.codexAuthSecretName=wh-yard-codex-auth"
    $do_agy            && echo "  --set agentAuth.agyAuthSecretName=wh-yard-agy-auth"
    [[ -n "$agy_adc_path" ]] && echo "  --set agentAuth.agyAdcSecretName=wh-yard-agy-adc"
fi
