#!/usr/bin/env bash
# Makes one part of the installed chart fail, for the failure runs of
# deploy/loadtest/nightly.sh:
#
#   worker     kills worker a's process
#   redis      kills Redis (what it had not saved yet is lost)
#   nats       kills the NATS server; its stored alerts are still there after
#   nats-data  deletes the NATS pod together with its stored alerts
#
# A process is killed with SIGKILL through its node's container runtime, as a
# crash or the kernel's out-of-memory killer would: it gets no chance to close
# connections or release anything. Kubernetes then restarts it. The nodes
# must be local containers (kind or k3d).
#
# Settings (environment): RELEASE. Returns once the replacement is ready.
set -euo pipefail

what=${1:?usage: fail.sh worker|redis|nats|nats-data}
release=${RELEASE:-pg}

case "$what" in
  worker) component=worker-a ;;
  redis) component=dev-redis ;;
  nats | nats-data) component=dev-nats ;;
  *) echo "cannot make '$what' fail" >&2; exit 2 ;;
esac
selector="app.kubernetes.io/instance=$release,app.kubernetes.io/component=$component"

pod_field() {
  kubectl get pods -l "$selector" -o jsonpath="{.items[0]$1}"
}

pod=$(pod_field .metadata.name)
container=$(pod_field '.status.containerStatuses[0].containerID')
node=$(pod_field .spec.nodeName)
started=$SECONDS

if [ "$what" = nats-data ]; then
  kubectl delete pod "$pod" --grace-period 0 --force
else
  docker exec "$node" crictl stop --timeout 0 "${container#*://}"
fi
echo "FAILED $what: $pod on $node at $(date -u +%H:%M:%S)"

# Ready again: another container than the one that was killed.
while :; do
  now=$(pod_field '.status.containerStatuses[0].containerID' 2>/dev/null || true)
  ready=$(pod_field '.status.containerStatuses[0].ready' 2>/dev/null || true)
  if [ -n "$now" ] && [ "$now" != "$container" ] && [ "$ready" = true ]; then
    break
  fi
  if [ $((SECONDS - started)) -ge 180 ]; then
    echo "the replacement of $what was not ready within 3 minutes" >&2
    kubectl get pods -o wide >&2
    exit 1
  fi
  sleep 0.5
done
echo "REPLACED $what: ready after about $((SECONDS - started)) s"
