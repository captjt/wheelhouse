#!/usr/bin/env bash
# Bootstrap a local kind + gVisor + agent-sandbox + Yard cluster for Wheelhouse Kubernetes
# worker pool testing (e.g. on mbp). Safe to re-run: each step skips what is already in place,
# uses an isolated kubeconfig (.kube/wh-yard-kind.config) so ~/.kube/config is never touched,
# and never prints or logs Yard tenant tokens.
#
# Usage:
#   deploy/k8s/bootstrap-kind.sh [--build] [--no-images] [--cni kindnet|cilium] \
#     [--yard-chart PATH_OR_OCI] [--yard-version VER] \
#     [--yard-system-image IMG:TAG] [--yard-base-image IMG:TAG]
#
# Options:
#   --build                    Always rebuild wh-yard-connector:dev, wh-sandbox-worker:dev,
#                              wh-sandbox-rex:dev and load them into the kind node.
#   --no-images                Skip building/loading the three Wheelhouse images (bootstrap cluster + Yard only).
#   --cni kindnet|cilium       CNI to install (default: kindnet; use `cilium` for real NetworkPolicy enforcement).
#   --yard-chart PATH_OR_OCI   Yard Helm chart directory or OCI ref (env: WH_YARD_CHART).
#   --yard-version VER         Yard OCI chart version & default image tag (env: WH_YARD_VERSION, default: 0.2.0).
#   --yard-system-image IMG    Override yard-system image (env: WH_YARD_SYSTEM_IMAGE).
#   --yard-base-image IMG      Override yard-base image (env: WH_YARD_BASE_IMAGE).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
HERE="$ROOT/deploy/k8s"
CLUSTER="${WH_KIND_CLUSTER:-wh-yard}"
NODE="${CLUSTER}-control-plane"
YARD_NS="yard-system"
TENANT_NS="wheelhouse-yard"
CONN_NS="wheelhouse-system"
CNI="${WH_KIND_CNI:-kindnet}"
CILIUM_VERSION="1.20.6"
YARD_VERSION="${WH_YARD_VERSION:-0.2.0}"
YARD_CHART="${WH_YARD_CHART:-oci://ghcr.io/captjt/charts/yard}"
YARD_SYSTEM_IMAGE="${WH_YARD_SYSTEM_IMAGE:-}"
YARD_BASE_IMAGE="${WH_YARD_BASE_IMAGE:-}"
AGENT_SANDBOX_URL="https://github.com/kubernetes-sigs/agent-sandbox/releases/download/v1.0.13/sandbox-with-extensions.yaml"
GVISOR_RELEASE="20261130"

export KUBECONFIG="${WH_KIND_KUBECONFIG:-$ROOT/.kube/wh-yard-kind.config}"

gvisor_sha512() {
    case "$1" in
        aarch64) echo "a4b84d18a5908a9aecf9fc4267d0832d8232a7cb199bd0b29a71c7f08aace9935a2fc98f543b29ac1479524a59a2837ba5e1716d2cf81cf1d0714cb83d07c617" ;;
        x86_64)  echo "8f8f9763dc3dc7df0962ad1cd694d06542154f9b56bfc5d385d94efb698a55e5bef9835841840f173725c3a8f029c33d786f6902225dbd05edeb5984fa2c2a55" ;;
        *) return 1 ;;
    esac
}

usage() {
    echo "usage: deploy/k8s/bootstrap-kind.sh [--build] [--no-images] [--cni kindnet|cilium] [--yard-chart PATH_OR_OCI] [--yard-version VER] [--yard-system-image IMG:TAG] [--yard-base-image IMG:TAG]" >&2
    exit 2
}

need_arg() {
    if [[ "$2" -lt 2 ]]; then
        echo "missing value for $1" >&2
        usage
    fi
}

force_build=false
build_images=true
while [[ $# -gt 0 ]]; do
    case "$1" in
        --build)     force_build=true ;;
        --no-images) build_images=false ;;
        --cni)
            need_arg "$1" "$#"
            CNI="$2"
            shift
            ;;
        --yard-chart)
            need_arg "$1" "$#"
            YARD_CHART="$2"
            shift
            ;;
        --yard-version)
            need_arg "$1" "$#"
            YARD_VERSION="$2"
            shift
            ;;
        --yard-system-image)
            need_arg "$1" "$#"
            YARD_SYSTEM_IMAGE="$2"
            shift
            ;;
        --yard-base-image)
            need_arg "$1" "$#"
            YARD_BASE_IMAGE="$2"
            shift
            ;;
        -h|--help)
            awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *) usage ;;
    esac
    shift
done

case "$CNI" in
    kindnet|cilium) ;;
    *) echo "error: --cni must be 'kindnet' or 'cilium' (got '$CNI')" >&2; exit 2 ;;
esac

YARD_SYSTEM_IMAGE="${YARD_SYSTEM_IMAGE:-ghcr.io/captjt/yard-system:${YARD_VERSION}}"
YARD_BASE_IMAGE="${YARD_BASE_IMAGE:-ghcr.io/captjt/yard-base:${YARD_VERSION}}"

split_image_ref() {
    local ref="$1"
    local last_segment="${ref##*/}"
    if [[ "$last_segment" == *:* ]]; then
        IMG_REPO="${ref%:*}"
        IMG_TAG="${ref##*:}"
    else
        IMG_REPO="$ref"
        IMG_TAG="latest"
    fi
    if [[ "$IMG_TAG" == "dev" ]]; then
        IMG_PULL_POLICY="Never"
    else
        IMG_PULL_POLICY="IfNotPresent"
    fi
}

t0=$(date +%s)
say() { printf '%5ss  %s\n' "$(($(date +%s) - t0))" "$*"; }
die() { echo "bootstrap-kind: $*" >&2; exit 1; }
sha512() { if command -v sha512sum >/dev/null 2>&1; then sha512sum "$1"; else shasum -a 512 "$1"; fi | cut -d' ' -f1; }

# 0. Prerequisites
docker info >/dev/null 2>&1 || die "Docker is not running"
command -v kind    >/dev/null 2>&1 || die "kind is not installed (brew install kind)"
command -v kubectl >/dev/null 2>&1 || die "kubectl is not installed"
command -v helm    >/dev/null 2>&1 || die "helm is not installed"

# On headless macOS SSH sessions, Docker Desktop's keychain credential helper fails even when
# pulling public images (ghcr.io, docker.io). Use an isolated anonymous DOCKER_CONFIG when the
# helper cannot access the keychain, leaving ~/.docker/config.json untouched.
if [[ -z "${DOCKER_CONFIG:-}" && -f "$HOME/.docker/config.json" ]] && grep -q '"credsStore"' "$HOME/.docker/config.json"; then
    cred_store=$(sed -n 's/.*"credsStore"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$HOME/.docker/config.json" | head -n 1)
    if [[ -n "$cred_store" ]] && command -v "docker-credential-${cred_store}" >/dev/null 2>&1; then
        err_out=$(printf 'ghcr.io\n' | "docker-credential-${cred_store}" get 2>&1 || true)
        if grep -qiE 'keychain|cannot be accessed|interaction' <<<"$err_out"; then
            export DOCKER_HOST="${DOCKER_HOST:-$(docker context inspect --format '{{.Endpoints.docker.Host}}' 2>/dev/null || true)}"
            anon_docker_cfg="$ROOT/.tmp/k8s/docker-anon"
            mkdir -p "$anon_docker_cfg"
            rm -f "$anon_docker_cfg/cli-plugins"
            cat >"$anon_docker_cfg/config.json" <<'JSON'
{
  "cliPluginsExtraDirs": [
    "/Applications/Docker.app/Contents/Resources/cli-plugins",
    "/usr/local/lib/docker/cli-plugins"
  ],
  "auths": {
    "ghcr.io": {"auth": ""},
    "gcr.io": {"auth": ""},
    "docker.io": {"auth": ""},
    "registry-1.docker.io": {"auth": ""},
    "https://index.docker.io/v1/": {"auth": ""}
  }
}
JSON
            export DOCKER_CONFIG="$anon_docker_cfg"
            export DOCKER_BUILDKIT=1
            export HELM_REGISTRY_CONFIG="$anon_docker_cfg/config.json"
        fi
    fi
fi

tmp_dirs=()
cleanup() {
    for d in "${tmp_dirs[@]:-}"; do
        if [[ -n "$d" ]]; then
            rm -rf "$d"
        fi
    done
}
trap cleanup EXIT

# 1. Create or reuse kind cluster (with CNI mismatch guard & optional Cilium install)
mkdir -p "$(dirname "$KUBECONFIG")" "$ROOT/.tmp/k8s"
if grep -qx "$CLUSTER" < <(kind get clusters 2>/dev/null); then
    say "kind cluster $CLUSTER already exists"
    kind export kubeconfig --name "$CLUSTER" --kubeconfig "$KUBECONFIG" >/dev/null
    has_kindnet=false
    kubectl -n kube-system get ds kindnet >/dev/null 2>&1 && has_kindnet=true
    if [[ "$CNI" == "cilium" ]] && $has_kindnet; then
        die "kind cluster $CLUSTER was created with kindnet, not cilium; recreate it (kind delete cluster --name $CLUSTER --kubeconfig $KUBECONFIG) and re-run with --cni cilium"
    fi
    if [[ "$CNI" == "kindnet" ]] && ! $has_kindnet; then
        die "kind cluster $CLUSTER was created without kindnet (likely --cni cilium); pass --cni cilium or recreate it (kind delete cluster --name $CLUSTER --kubeconfig $KUBECONFIG)"
    fi
else
    if [[ "$CNI" == "cilium" ]]; then
        say "creating kind cluster $CLUSTER (without default CNI; Cilium next)"
        kind create cluster --name "$CLUSTER" --config "$HERE/kind-cluster-cilium.yaml" --kubeconfig "$KUBECONFIG"
    else
        say "creating kind cluster $CLUSTER"
        kind create cluster --name "$CLUSTER" --config "$HERE/kind-cluster.yaml" --kubeconfig "$KUBECONFIG" --wait 120s
    fi
fi

if [[ "$CNI" == "cilium" ]]; then
    if ! kubectl -n kube-system get ds cilium >/dev/null 2>&1; then
        say "installing Cilium ${CILIUM_VERSION} (real NetworkPolicy enforcement)"
        helm upgrade --install cilium cilium --repo https://helm.cilium.io/ --version "$CILIUM_VERSION" \
            --namespace kube-system \
            --set image.pullPolicy=IfNotPresent \
            --set ipam.mode=kubernetes \
            --set kubeProxyReplacement=false \
            --set operator.replicas=1 \
            --wait --timeout 5m >/dev/null
    else
        say "Cilium is already installed in $CLUSTER"
    fi
    say "waiting for Cilium, CoreDNS, and node $NODE"
    kubectl -n kube-system rollout status ds/cilium --timeout=300s >/dev/null
    kubectl -n kube-system rollout status deploy/coredns --timeout=180s >/dev/null
    kubectl wait --for=condition=Ready "node/$NODE" --timeout=180s >/dev/null
fi

# 2. Install pinned gVisor into kind node
docker exec "$NODE" grep -q 'runtimes.runsc' /etc/containerd/config.toml || \
    die "kind node $NODE is missing containerd runsc runtime; recreate cluster with deploy/k8s/kind-cluster.yaml"
want="release-$GVISOR_RELEASE"
runsc_ver() { docker exec "$NODE" runsc --version 2>/dev/null || true; }
if grep -q "$want" <<<"$(runsc_ver)" && docker exec "$NODE" test -x /usr/local/bin/gvisor-bin/gvisor_sentry; then
    say "gVisor $want already installed in $NODE"
else
    arch=$(docker exec "$NODE" uname -m)
    sum=$(gvisor_sha512 "$arch") || die "unsupported node arch $arch"
    cache="$ROOT/.tmp/k8s/gvisor/$want/$arch"
    tarball="$cache/gvisor.tar.bz2"
    mkdir -p "$cache"
    if [[ ! -f "$tarball" || "$(sha512 "$tarball")" != "$sum" ]]; then
        say "downloading gVisor $want ($arch)"
        curl -fsSL -o "$tarball" "https://storage.googleapis.com/gvisor/releases/release/$GVISOR_RELEASE/$arch/gvisor.tar.bz2"
        [[ "$(sha512 "$tarball")" == "$sum" ]] || die "gVisor tarball checksum mismatch"
    fi
    say "installing gVisor $want into $NODE"
    unpacked=$(mktemp -d)
    tmp_dirs+=("$unpacked")
    tar -xjf "$tarball" -C "$unpacked"
    docker cp "$unpacked/." "$NODE:/usr/local/bin/"
    grep -q "$want" <<<"$(runsc_ver)" || die "runsc version verification failed"
fi

# RuntimeClass gvisor
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata:
  name: gvisor
handler: runsc
YAML

# 3. Install agent-sandbox v1.0.13
say "applying agent-sandbox v1.0.13"
kubectl apply --server-side --force-conflicts -f "$AGENT_SANDBOX_URL" >/dev/null
kubectl wait --for=condition=Established --timeout=60s \
    crd/sandboxes.agents.x-k8s.io \
    crd/sandboxclaims.extensions.agents.x-k8s.io \
    crd/sandboxtemplates.extensions.agents.x-k8s.io \
    crd/sandboxwarmpools.extensions.agents.x-k8s.io >/dev/null
kubectl -n agent-sandbox-system rollout status deploy/agent-sandbox-controller --timeout=300s >/dev/null

# 4. Load local or pull released Yard images into the kind node & host Docker
for img in "$YARD_SYSTEM_IMAGE" "$YARD_BASE_IMAGE"; do
    split_image_ref "$img"
    if docker image inspect "$img" >/dev/null 2>&1; then
        if [[ "$IMG_TAG" == "dev" ]] || ! docker exec "$NODE" crictl inspecti "$img" >/dev/null 2>&1; then
            say "loading local image $img into kind cluster $CLUSTER"
            if ! kind load docker-image "$img" --name "$CLUSTER" >/dev/null 2>&1; then
                if [[ "$IMG_TAG" == "dev" ]]; then
                    die "failed to load local dev image $img into kind cluster $CLUSTER"
                fi
                say "falling back to crictl pull for $img in kind node $NODE"
                docker exec "$NODE" crictl pull "$img" >/dev/null
            fi
        fi
    else
        say "pulling $img into Docker"
        docker pull -q "$img" >/dev/null
        if ! docker exec "$NODE" crictl inspecti "$img" >/dev/null 2>&1; then
            say "pulling $img into kind node $NODE"
            docker exec "$NODE" crictl pull "$img" >/dev/null
        fi
    fi
done

# 5. Install Yard Helm chart with tenant `wheelhouse-yard` allowed Wheelhouse templates
case "$(docker exec "$NODE" uname -m)" in
    aarch64|arm64) node_arch=arm64 ;;
    *)             node_arch=amd64 ;;
esac

split_image_ref "$YARD_SYSTEM_IMAGE"
SYS_REPO="$IMG_REPO"
SYS_TAG="$IMG_TAG"
SYS_PULL_POLICY="$IMG_PULL_POLICY"

split_image_ref "$YARD_BASE_IMAGE"
BASE_REPO="$IMG_REPO"
BASE_TAG="$IMG_TAG"
BASE_PULL_POLICY="$IMG_PULL_POLICY"

yard_vals="$ROOT/.tmp/k8s/yard-values.yaml"
cat >"$yard_vals" <<YAML
images:
  system:
    repository: ${SYS_REPO}
    tag: "${SYS_TAG}"
    pullPolicy: ${SYS_PULL_POLICY}
  base:
    repository: ${BASE_REPO}
    tag: "${BASE_TAG}"
    pullPolicy: ${BASE_PULL_POLICY}
api:
  service:
    type: NodePort
    nodePort: 30797
rexClaude:
  enabled: true
  arch: ${node_arch}
  max: 2
tenants:
  - name: ${TENANT_NS}
    templates:
      - rex-wh
      - rex-review-wh
      - rex-claude-wh
YAML

yard_chart_args=("$YARD_CHART")
if [[ -d "$YARD_CHART" ]]; then
    say "installing local Yard chart ${YARD_CHART} (${node_arch}, tenant ${TENANT_NS})"
else
    yard_chart_args+=(--version "$YARD_VERSION")
    say "installing Yard ${YARD_VERSION} chart (${node_arch}, tenant ${TENANT_NS})"
fi
if kubectl get crd yardtemplates.yard.dev >/dev/null 2>&1; then
    helm show crds "${yard_chart_args[@]}" | kubectl apply --server-side --force-conflicts -f - >/dev/null
fi
helm upgrade --install yard "${yard_chart_args[@]}" \
    --namespace "$YARD_NS" --create-namespace --take-ownership \
    --values "$yard_vals" --wait --timeout 5m >/dev/null
kubectl wait --for=condition=Established --timeout=60s \
    crd/yardtemplates.yard.dev crd/yardtenants.yard.dev crd/yardsandboxes.yard.dev crd/yardtasks.yard.dev >/dev/null
kubectl -n "$YARD_NS" rollout status deploy/yard-controller deploy/yard-egress --timeout=180s >/dev/null

# Wait for Yard API healthz on 127.0.0.1:7300
for _ in $(seq 1 30); do
    curl -fsS -m 2 http://127.0.0.1:7300/healthz >/dev/null 2>&1 && break
    sleep 1
done
curl -fsS -m 5 http://127.0.0.1:7300/healthz >/dev/null || die "Yard API did not answer on http://127.0.0.1:7300/healthz"

# 6. Create connector namespace and mint a read,manage (never attach) Yard tenant token into Secret wh-yard-token
kubectl create namespace "$CONN_NS" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
if kubectl -n "$CONN_NS" get secret wh-yard-token >/dev/null 2>&1; then
    say "Secret ${CONN_NS}/wh-yard-token already exists"
else
    say "minting read,manage Yard token for tenant ${TENANT_NS} -> Secret ${CONN_NS}/wh-yard-token"
    tok_dir=$(mktemp -d)
    chmod 0700 "$tok_dir"
    tmp_dirs+=("$tok_dir")
    (umask 077 && kind get kubeconfig --internal --name "$CLUSTER" >"$tok_dir/kube.config")
    # Mint using the released yard-system container on kind's docker network; token never hits stdout or argv.
    docker run --rm --network kind --user "$(id -u):$(id -g)" \
        -e KUBECONFIG=/work/kube.config \
        -v "$tok_dir:/work" \
        "$YARD_SYSTEM_IMAGE" \
        yard-controller token create \
        --namespace "$YARD_NS" --tenant "$TENANT_NS" --scopes read,manage --out /work/token >/dev/null
    kubectl -n "$CONN_NS" create secret generic wh-yard-token --from-file=token="$tok_dir/token" >/dev/null
    rm -rf "$tok_dir"
fi

# 7. Build & load Wheelhouse's 3 Linux images into kind
if $build_images; then
    need_build=false
    for img in wh-yard-connector:dev wh-sandbox-worker:dev wh-sandbox-rex:dev; do
        if $force_build || ! docker image inspect "$img" >/dev/null 2>&1; then
            need_build=true
        fi
    done
    if $need_build; then
        say "building wh-yard-connector:dev, wh-sandbox-worker:dev, wh-sandbox-rex:dev (linux/${node_arch})"
        docker build --platform "linux/${node_arch}" -f "$HERE/Dockerfile.wh" --target connector \
            --build-arg "YARD_BASE_IMAGE=${YARD_BASE_IMAGE}" -t wh-yard-connector:dev "$ROOT"
        docker build --platform "linux/${node_arch}" -f "$HERE/Dockerfile.wh" --target sandbox-worker \
            --build-arg "YARD_BASE_IMAGE=${YARD_BASE_IMAGE}" -t wh-sandbox-worker:dev "$ROOT"
        docker build --platform "linux/${node_arch}" -f "$HERE/Dockerfile.wh" --target sandbox-rex \
            --build-arg "YARD_BASE_IMAGE=${YARD_BASE_IMAGE}" -t wh-sandbox-rex:dev "$ROOT"
    else
        say "dev images already built (pass --build to rebuild)"
    fi
    say "loading Wheelhouse dev images into kind cluster $CLUSTER"
    kind load docker-image wh-yard-connector:dev wh-sandbox-worker:dev wh-sandbox-rex:dev --name "$CLUSTER"
fi

say "done. KUBECONFIG=$KUBECONFIG"
say "next: deploy charts/wheelhouse-yard into namespace ${CONN_NS} with deploy/k8s/values-mbp-kind.yaml"
