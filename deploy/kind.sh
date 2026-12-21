#!/usr/bin/env bash
# gratefulagents on a local Kind cluster named grateful-next.
#
#   deploy/kind.sh          make the cluster if there is none, build both
#                           images and load them, and install or upgrade the
#                           chart. Safe to run again.
#   deploy/kind.sh delete   delete the cluster.
#
# It keeps its own kubeconfig, $GRATEFUL_KUBECONFIG or
# ~/.grateful-next/kind/kubeconfig, and never reads or changes yours.
# GRATEFUL_CLUSTER names another cluster, such as one for tests; give that a
# kubeconfig of its own too. SERVER_IMAGE and RUNNER_IMAGE name images to load
# instead of building.
set -euo pipefail

cluster=${GRATEFUL_CLUSTER:-grateful-next}
context=kind-$cluster
release=grateful
namespace=grateful
node_port=30080
calico=v3.33.1
root=$(cd "$(dirname "$0")/.." && pwd)
export KUBECONFIG=${GRATEFUL_KUBECONFIG:-$HOME/.grateful-next/kind/kubeconfig}

kc() { kubectl --kubeconfig "$KUBECONFIG" --context "$context" "$@"; }

for tool in docker kind kubectl helm; do
  command -v "$tool" >/dev/null || { echo "kind.sh needs $tool." >&2; exit 1; }
done

if [ "${1:-}" = delete ]; then
  kind delete cluster --name "$cluster" --kubeconfig "$KUBECONFIG"
  exit
fi
mkdir -p "$(dirname "$KUBECONFIG")"

if ! kind get clusters | grep -qx "$cluster"; then
  # Kind's own network does not keep pods from reaching their node, the API
  # server among them, whatever the network policies say, so Calico takes
  # its place. The server's port is published on a free port of 127.0.0.1.
  kind create cluster --name "$cluster" --kubeconfig "$KUBECONFIG" --config - <<EOF
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
networking:
  disableDefaultCNI: true
  podSubnet: 192.168.0.0/16
nodes:
  - role: control-plane
    extraPortMappings:
      - containerPort: $node_port
        hostPort: 0
        listenAddress: 127.0.0.1
    kubeadmConfigPatches:
      - |
        kind: KubeletConfiguration
        podPidsLimit: 1024
EOF
fi
# Again on every run, in case the last one stopped partway.
kind export kubeconfig --name "$cluster" --kubeconfig "$KUBECONFIG" >/dev/null
kc apply --server-side --force-conflicts \
  -f "https://raw.githubusercontent.com/projectcalico/calico/$calico/manifests/calico.yaml" >/dev/null
kc -n kube-system rollout status daemonset/calico-node --timeout=5m
kc wait --for=condition=Ready nodes --all --timeout=5m >/dev/null

image() {
  local name=$1 dockerfile=$2 given=$3
  if [ -n "$given" ]; then
    echo "$given"
    return
  fi
  if [ ! -f "$root/deploy/$dockerfile" ]; then
    echo "There is no deploy/$dockerfile to build $name from." >&2
    exit 1
  fi
  docker build -q -f "$root/deploy/$dockerfile" -t "$name:kind" "$root" >/dev/null
  echo "$name:kind"
}
server_image=$(image grateful-server server.Dockerfile "${SERVER_IMAGE:-}")
runner_image=$(image grateful-runner runner.Dockerfile "${RUNNER_IMAGE:-}")
kind load docker-image --name "$cluster" "$server_image" "$runner_image"

# Runners are sized for a laptop.
helm upgrade --install "$release" "$root/deploy/chart" \
  --kubeconfig "$KUBECONFIG" --kube-context "$context" \
  --namespace "$namespace" --create-namespace \
  --set server.image.repository="${server_image%:*}" \
  --set server.image.tag="${server_image##*:}" \
  --set runner.image.repository="${runner_image%:*}" \
  --set runner.image.tag="${runner_image##*:}" \
  --set server.service.type=NodePort \
  --set server.service.nodePort=$node_port \
  --set runner.cpu=1 \
  --set runner.cpuRequest=100m \
  --set runner.memory=2Gi \
  --set runner.disk=8Gi \
  --set runner.tmp=2Gi \
  --wait --timeout 5m >/dev/null
# The images may have changed under the same names.
kc -n "$namespace" rollout restart deployment/$release-server >/dev/null
kc -n "$namespace" rollout status deployment/$release-server --timeout=5m >/dev/null

port=$(docker port "$cluster-control-plane" "$node_port/tcp" | head -n 1)
cat <<EOF

gratefulagents is running on Kind.

  Server:         http://${port/0.0.0.0/127.0.0.1}
  Install token:  kubectl --kubeconfig '$KUBECONFIG' --context $context -n $namespace \\
                    get secret $release -o jsonpath='{.data.install-token}' | base64 -d
  Delete it all:  $0 delete
EOF
