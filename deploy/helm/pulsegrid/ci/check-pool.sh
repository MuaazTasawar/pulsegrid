#!/usr/bin/env bash
# Checks a worker pool of the release: every pod is ready, and together they
# hold every shard of the pool exactly once. Waits up to two minutes for the
# pool to settle (after a scale or a restart).
#
# usage: check-pool.sh <statefulset> <expected pod count> <expected shard count>
set -euo pipefail
sts=$1 pods=$2 shards=$3
ns=${NAMESPACE:-default}
port=${WORKER_PORT:-8081}

kubectl -n "$ns" rollout status "statefulset/$sts" --timeout 3m

deadline=$((SECONDS + 120))
while :; do
  problem=""
  held=()
  for i in $(seq 0 $((pods - 1))); do
    pod="$sts-$i"
    if ! body=$(kubectl -n "$ns" get --raw "/api/v1/namespaces/$ns/pods/$pod:$port/proxy/ready" 2>/dev/null); then
      problem="$pod is not ready"
      break
    fi
    mapfile -t mine < <(jq -r '.shards[]' <<<"$body")
    echo "  $pod: ${#mine[@]} shards, $(jq -c '.pool' <<<"$body")"
    held+=("${mine[@]}")
  done
  # A pod beyond the expected count must be gone.
  if [ -z "$problem" ] && kubectl -n "$ns" get pod "$sts-$pods" >/dev/null 2>&1; then
    problem="$sts-$pods still exists"
  fi
  if [ -z "$problem" ]; then
    total=${#held[@]}
    distinct=$(printf '%s\n' "${held[@]}" | sort -u | grep -c . || true)
    if [ "$total" -eq "$shards" ] && [ "$distinct" -eq "$shards" ]; then
      echo "pool $sts: $pods pods hold all $shards shards, each once"
      exit 0
    fi
    problem="held $total shards ($distinct distinct), expected $shards"
  fi
  if [ $SECONDS -ge $deadline ]; then
    echo "pool $sts did not settle: $problem"
    exit 1
  fi
  echo "  waiting: $problem"
  sleep 3
done
