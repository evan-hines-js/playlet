#!/usr/bin/env bash
# Exercise the public SDK against the pinned OpenShell Kubernetes driver.
set -euo pipefail
cd "$(dirname "$0")/.."

# kind and the gateway use the selected Lima engine. The SDK stays on the host.
if ! command -v limactl >/dev/null; then
    echo "SKIP check-kind: limactl is unavailable"
    exit 0
fi
instances=$(limactl list --format '{{if eq .Status "Running"}}{{.Dir}}{{end}}')
engine=
while IFS= read -r dir; do
    [[ -n $dir && -S $dir/sock/docker.sock ]] || continue
    [[ -z ${PLAYLET_LIMA_INSTANCE:-} || ${dir##*/} == "$PLAYLET_LIMA_INSTANCE" ]] || continue
    engine=$dir
    break
done <<<"$instances"
if [[ -z $engine ]]; then
    echo "SKIP check-kind: no running Lima Docker instance${PLAYLET_LIMA_INSTANCE:+ named $PLAYLET_LIMA_INSTANCE}"
    exit 0
fi
unset DOCKER_CONTEXT
export DOCKER_HOST="unix://$engine/sock/docker.sock"
echo "Running kind on Lima instance ${engine##*/}"

upstream=runtime/openshell
# Published image tag for the pinned submodule (shallow clones may lack tags).
release=0.1.11
cli=${OPENSHELL_BIN:-openshell}
for tool in "$cli" docker kind kubectl helm jq timeout; do
    command -v "$tool" >/dev/null || { echo "Missing check-kind prerequisite: $tool" >&2; exit 1; }
done
[[ $("$cli" --version) == "openshell $release" ]] || {
    echo "Use the OpenShell CLI from $release" >&2; exit 1;
}
timeout 15 docker info >/dev/null
git submodule update --init --depth 1 -- "$upstream"
cargo build --locked --example run

work=$(mktemp -d)
cluster="playlet-e2e-$(date +%s)-$$"
export KIND_EXPERIMENTAL_PROVIDER=docker KUBECONFIG="$work/kubeconfig"
forward=
# shellcheck disable=SC2329 # Invoked by the EXIT trap.
cleanup() {
    local status=$?
    trap - EXIT
    if [[ -n $forward ]]; then kill "$forward" 2>/dev/null || true; fi
    if [[ $status != 0 && -s $KUBECONFIG ]]; then
        kubectl --request-timeout=5s get pods -A -o wide >&2 || true
        kubectl --request-timeout=5s get events -n openshell --sort-by=.lastTimestamp >&2 || true
    fi
    timeout 120 kind delete cluster --name "$cluster" || status=1
    rm -rf -- "$work"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
timeout 360 kind create cluster --name "$cluster" --kubeconfig "$KUBECONFIG" --wait 120s
bash "$upstream/e2e/support/install-agent-sandbox.sh" --context "kind-$cluster"
helm install openshell "$upstream/deploy/helm/openshell" -n openshell --create-namespace \
    --set-string global.image.tag="$release" --set server.auth.allowUnauthenticatedUsers=true \
    --wait --timeout 5m

# Keep the chart's client certificates and gateway selection local to this run.
unset OPENSHELL_GATEWAY_ENDPOINT OPENSHELL_GATEWAY_INSECURE OPENSHELL_GATEWAY OPENSHELL_WORKSPACE
export XDG_CONFIG_HOME="$work/config" XDG_STATE_HOME="$work/state"
umask 077
tls="$XDG_CONFIG_HOME/openshell/gateways/$cluster/mtls"
mkdir -p "$tls"
for file in ca.crt tls.crt tls.key; do
    kubectl -n openshell get secret openshell-client-tls \
        -o "go-template={{index .data \"$file\" | base64decode}}" >"$tls/$file"
done
kubectl -n openshell port-forward --address=127.0.0.1 svc/openshell :8080 >"$work/forward" 2>&1 &
forward=$!
port=
for ((i=0; i<100; i++)); do
    port=$(sed -n 's/^Forwarding from 127\.0\.0\.1:\([0-9]*\) -> .*/\1/p' "$work/forward")
    [[ -n $port ]] && break
    kill -0 "$forward" || { cat "$work/forward" >&2; exit 1; }
    sleep 0.1
done
[[ -n $port ]] || { cat "$work/forward" >&2; exit 1; }
"$cli" gateway add --local --name "$cluster" "https://127.0.0.1:$port"
export OPENSHELL_GATEWAY="$cluster" OPENSHELL_BIN="$cli"

# Record the collection revision so short-lived pods are observable after exec and delete.
pods=/api/v1/namespaces/openshell/pods
revision=$(kubectl get --raw "$pods" | jq -er '.metadata.resourceVersion')
input=$(jq -nc --arg id "$cluster" '{message:$id}')
report=$(printf '%s\n' "$input" | cargo run --quiet --locked --example run -- \
    examples/echo.json demo echo "$cluster")
jq -es --arg id "$cluster" --argjson input "$input" \
    'length == 1 and (.[0] | .status == "success" and (.outputs.result | fromjson) == {task_id:$id,input:$input})' \
    <<<"$report" >/dev/null

image=$(jq -er '.workers.demo.sandbox.source.image' examples/echo.json)
sandbox=$(kubectl --request-timeout=15s get --raw \
    "$pods?watch=true&resourceVersion=$revision&labelSelector=openshell.ai%2Fboundary-role%3Dworkload&timeoutSeconds=3" |
    jq -ers --arg image "$image" '[.[] | .object | select(any(.spec.containers[]?; .image == $image)) |
        .metadata.labels["openshell.ai/boundary-pair"] | strings] | unique | select(length == 1) | .[0]')
for ((i=0; i<90; i++)); do
    workloads=$(kubectl --request-timeout=5s -n openshell get pods \
        -l "openshell.ai/boundary-pair=$sandbox" -o name)
    resources=$(kubectl --request-timeout=5s -n openshell get pods,sandboxes.agents.x-k8s.io \
        -l "openshell.ai/sandbox-id=$sandbox" -o name)
    if [[ -z $workloads && -z $resources ]]; then
        echo "Verified echo and Kubernetes cleanup for sandbox $sandbox"
        exit 0
    fi
    sleep 1
done
echo "Sandbox resources still present: $workloads $resources" >&2
exit 1
