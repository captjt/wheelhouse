#!/usr/bin/env bash
# Interactively create Kubernetes Secrets for native Claude Pro/Max, Codex ChatGPT Plus/Pro,
# and Antigravity (Google AI Pro/Ultra/Workspace) subscriptions in ANY Kubernetes cluster
# (`mbp` kind, GKE, EKS, k3s, etc.).
#
# Secrets are read from files or interactive hidden prompts / one-shot sign-in containers,
# uploaded straight to Kubernetes via `kubectl create secret`, and shredded locally.
# Nothing is ever printed to stdout, passed in argv, or written to git.
#
# Usage:
#   KUBECONFIG=.kube/wh-yard-kind.config deploy/k8s/create-auth-secrets.sh [--claude] [--codex] [--agy] [--all]
#
# Options:
#   --namespace NS   Target namespace (default: wheelhouse-system)
#   --claude         Create Secret `wh-yard-claude-auth` (key `oauth-token` from `claude setup-token`)
#   --codex          Create Secret `wh-yard-codex-auth`  (key `auth.json` via dedicated `codex login --device-auth`)
#   --agy            Create Secret `wh-yard-agy-auth`    (key `oauth-token`[, `oauth-session`] via headless Linux `agy login --no-browser`)
#   --rex-image IMG  Container image used by `--agy` for Linux headless login (default: wh-sandbox-rex:dev)
#   --all            Configure all three subscriptions (--claude --codex --agy)
set -euo pipefail

NS="wheelhouse-system"
REX_IMAGE="wh-sandbox-rex:dev"
do_claude=false
do_codex=false
do_agy=false

while [[ $# -gt 0 ]]; do
    case "$1" in
        --namespace) NS="$2"; shift ;;
        --rex-image) REX_IMAGE="$2"; shift ;;
        --claude)    do_claude=true ;;
        --codex)     do_codex=true ;;
        --agy)       do_agy=true ;;
        --all)       do_claude=true; do_codex=true; do_agy=true ;;
        -h|--help)
            awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done

if ! $do_claude && ! $do_codex && ! $do_agy; then
    echo "Specify at least one of --claude, --codex, --agy, or --all (see --help)." >&2
    exit 2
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

if $do_claude; then
    echo ""
    echo "=== Claude Pro / Max Subscription (wh-yard-claude-auth) ==="
    echo "Run 'claude setup-token' on a Mac with a browser to generate a 1-year sk-ant-oat01-... token."
    printf "Paste sk-ant-oat01-... token (hidden input) and press Enter: "
    IFS= read -r -s claude_tok
    echo ""
    claude_tok=$(printf '%s' "$claude_tok" | tr -d '\r\n[:space:]')
    if [[ -z "$claude_tok" ]]; then
        echo "error: empty token" >&2
        exit 1
    fi
    (umask 077 && printf '%s\n' "$claude_tok" >"$tmpd/oauth-token")
    unset claude_tok
    upsert_secret wh-yard-claude-auth --from-file=oauth-token="$tmpd/oauth-token"
    rm -f "$tmpd/oauth-token"
fi

if $do_codex; then
    echo ""
    echo "=== Codex ChatGPT Plus / Pro Subscription (wh-yard-codex-auth) ==="
    echo "Starting a dedicated 'codex login --device-auth' session for this cluster (never sharing"
    echo "your Mac's ~/.codex/auth.json). The single-leader connector owns and rotates its refresh"
    echo "token on its PVC and injects stripped access-only auth.json files into sandboxes."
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
    upsert_secret wh-yard-codex-auth --from-file=auth.json="$codex_file"
    rm -rf "$codex_home"
fi

if $do_agy; then
    echo ""
    echo "=== Antigravity (agy) Google Subscription (wh-yard-agy-auth) ==="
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
    fi
    if [[ -s "$tok_legacy" ]]; then
        args+=(--from-file=oauth-token="$tok_legacy")
    fi
    if [[ -e "$sess_file" ]]; then
        if [[ ! -s "$sess_file" ]]; then
            (umask 077 && printf '1\n' >"$sess_file")
        fi
        args+=(--from-file=oauth-session="$sess_file")
    fi
    upsert_secret wh-yard-agy-auth "${args[@]}"
    rm -rf "$agy_home"
fi

echo ""
echo "Done. Enable these in Helm values (or --set):"
$do_claude && echo "  --set agentAuth.claudeOauthSecretName=wh-yard-claude-auth"
$do_codex  && echo "  --set agentAuth.codexAuthSecretName=wh-yard-codex-auth"
$do_agy    && echo "  --set agentAuth.agyAuthSecretName=wh-yard-agy-auth"
