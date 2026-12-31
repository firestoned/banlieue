#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# ec2-e2e-provider.sh: stop or start one ec2 Provider's workload, for the
# orphan e2e (crates/banlieue-provider-ec2/tests/e2e_orphan.rs, roadmap 24's
# definition of done). `make ec2-orphan-e2e` passes it to the test as
# BANLIEUE_E2E_PROVIDER_STOP and BANLIEUE_E2E_PROVIDER_START, and
# `make lambda-microvms-orphan-e2e` does the same with
# BANLIEUE_E2E_PROVIDER_WORKLOAD naming that class's Deployment.
#
#   stop    pause the Provider (so the operator leaves its Deployment alone),
#           scale the Deployment to zero and kill its pod with a one-second
#           grace period; returns once no provider pod is left.
#   start   scale the Deployment back to one, unpause the Provider, and
#           return once the rollout is available.
#
# Settings, all from the environment (nothing is baked in):
#   BANLIEUE_E2E_PROVIDER            the Provider (required)
#   BANLIEUE_E2E_PROVIDER_NAMESPACE  its namespace (default banlieue-system)
#   BANLIEUE_E2E_PROVIDER_WORKLOAD   its Deployment (default
#                                    banlieue-provider-ec2-<Provider>)
#   BANLIEUE_E2E_KUBE_CONTEXT        kubeconfig context (default current)
#   BANLIEUE_E2E_PROVIDER_TIMEOUT    kubectl wait timeout (default 300s)
#
# It changes the cluster (a patch, a scale, a pod delete), so it is only for
# a cluster the operator of the test owns.
set -euo pipefail

usage() {
  echo "usage: $0 stop|start (see the header for the environment)" >&2
  exit 2
}

[ $# -eq 1 ] || usage
provider="${BANLIEUE_E2E_PROVIDER:?set BANLIEUE_E2E_PROVIDER}"
namespace="${BANLIEUE_E2E_PROVIDER_NAMESPACE:-banlieue-system}"
workload="${BANLIEUE_E2E_PROVIDER_WORKLOAD:-banlieue-provider-ec2-${provider}}"
timeout="${BANLIEUE_E2E_PROVIDER_TIMEOUT:-300s}"
# The Deployment's immutable selector (banlieue-operator naming.rs).
selector="app.kubernetes.io/name=banlieue,banlieue.io/provider=${provider}"

kubectl_ns=(kubectl -n "$namespace")
if [ -n "${BANLIEUE_E2E_KUBE_CONTEXT:-}" ]; then
  kubectl_ns+=(--context "$BANLIEUE_E2E_KUBE_CONTEXT")
fi

pause() {
  "${kubectl_ns[@]}" patch provider "$provider" --type merge \
    -p "{\"spec\":{\"paused\":$1}}"
}

case "$1" in
  stop)
    pause true
    "${kubectl_ns[@]}" scale deployment "$workload" --replicas=0
    "${kubectl_ns[@]}" delete pod -l "$selector" --grace-period=1 --wait=false
    "${kubectl_ns[@]}" wait --for=delete pod -l "$selector" --timeout="$timeout"
    ;;
  start)
    "${kubectl_ns[@]}" scale deployment "$workload" --replicas=1
    pause false
    "${kubectl_ns[@]}" rollout status deployment "$workload" --timeout="$timeout"
    ;;
  *)
    usage
    ;;
esac
