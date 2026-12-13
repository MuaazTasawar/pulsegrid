#!/usr/bin/env bash
# The nightly load run, inside a cluster where the chart is installed with
# deploy/helm/pulsegrid/ci/load-values.yaml (release "pg") and the images
# pulsegrid:ci and pulsegrid-loadgen:ci are loaded:
#
#   1. starts AGENTS load agents (deploy/loadtest/agents.yaml),
#   2. runs `loadgen conduct` as a Job: every agent connects its devices,
#      they start together, and the conductor merges their results,
#   3. writes the merged result (JSON) to the file given as $1.
#
# Settings (environment): AGENTS, DEVICES_PER_AGENT, ALERTS, WARMUP_ALERTS,
# INTERVAL_MS, RELEASE. Exits non-zero if the run did not produce a result.
set -euo pipefail

out=${1:?usage: nightly.sh <result.json>}
here=$(cd "$(dirname "$0")" && pwd)
release=${RELEASE:-pg}
agents=${AGENTS:-3}
devices=${DEVICES_PER_AGENT:-1000}
alerts=${ALERTS:-40}
warmup=${WARMUP_ALERTS:-2}
interval=${INTERVAL_MS:-500}

# The agents' token only has to be unguessable for the length of the run.
token=$(head -c 24 /dev/urandom | base64 | tr -d '/+=')
kubectl create secret generic loadgen \
  --from-literal=token="$token" \
  --from-literal=operator-key=load-operator-key-not-for-production \
  --from-literal=coordinator="http://$release-pulsegrid-coordinator:8090" \
  --dry-run=client -o yaml | kubectl apply -f -

kubectl apply -f "$here/agents.yaml"
kubectl scale statefulset/loadgen-agent --replicas "$agents"
kubectl rollout status statefulset/loadgen-agent --timeout 5m
kubectl get pods -l app=loadgen-agent -o wide

agent_args=()
for i in $(seq 0 $((agents - 1))); do
  agent_args+=("--agent=http://loadgen-agent-$i.loadgen-agent:9600")
done

kubectl delete job loadgen-conduct --ignore-not-found --wait
# The result is printed on one line marked LOADGEN-RESULT, so it can be told
# apart from the conductor's progress lines in the pod's log.
kubectl apply -f - <<YAML
apiVersion: batch/v1
kind: Job
metadata:
  name: loadgen-conduct
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 2400
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: conduct
          image: pulsegrid-loadgen:ci
          imagePullPolicy: Never
          command: ["sh", "-c"]
          args:
            - |
              loadgen conduct ${agent_args[*]} \
                --devices $devices --alerts $alerts --warmup-alerts $warmup \
                --interval-ms $interval --prepare-timeout-secs 900 --json > /tmp/result.json
              code=\$?
              if [ -s /tmp/result.json ]; then echo "LOADGEN-RESULT \$(cat /tmp/result.json)"; fi
              exit \$code
          env:
            - name: LOADGEN_TOKEN
              valueFrom:
                secretKeyRef: { name: loadgen, key: token }
YAML

# Wait for the Job to succeed or fail (kubectl wait follows one condition).
deadline=$((SECONDS + 2400))
while :; do
  status=$(kubectl get job loadgen-conduct -o jsonpath='{.status.succeeded}/{.status.failed}')
  case "$status" in
    1/*) echo "the conductor finished"; break ;;
    */1) echo "the conductor failed"; break ;;
  esac
  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "the conductor did not finish in time" >&2
    break
  fi
  sleep 5
done

kubectl logs job/loadgen-conduct > "$out.log" || true
grep '^LOADGEN-RESULT ' "$out.log" | tail -1 | sed 's/^LOADGEN-RESULT //' > "$out" || true
grep -v '^LOADGEN-RESULT ' "$out.log" || true
if [ ! -s "$out" ]; then
  echo "the run produced no result" >&2
  exit 1
fi
echo "result written to $out"
