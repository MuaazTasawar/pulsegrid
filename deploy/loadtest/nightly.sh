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
# With FAILURE set (worker, redis, nats or nats-data), deploy/loadtest/fail.sh
# makes that part fail FAIL_AFTER_SECS after the agents started, the devices
# reconnect like real ones, and the result says how the system recovered.
#
# Settings (environment): AGENTS, DEVICES_PER_AGENT, ALERTS, WARMUP_ALERTS,
# INTERVAL_MS, SETUP_CONCURRENCY, LAT, LON, RELEASE, FAILURE, FAIL_AFTER_SECS,
# DROP_PER_SEC, DRAIN_SECS. Exits non-zero if the run did not produce a result
# or the failure could not be made.
set -euo pipefail

out=${1:?usage: nightly.sh <result.json>}
here=$(cd "$(dirname "$0")" && pwd)
release=${RELEASE:-pg}
agents=${AGENTS:-3}
devices=${DEVICES_PER_AGENT:-1000}
alerts=${ALERTS:-40}
warmup=${WARMUP_ALERTS:-2}
interval=${INTERVAL_MS:-500}
# Devices each agent sets up at once. The run measures delivery, not a
# connection storm: on one shared runner a burst of hundreds of setups at once
# makes the services answer 503 (retryable) to some of them.
setup=${SETUP_CONCURRENCY:-16}
failure=${FAILURE:-}
extra=""
if [ -n "$failure" ]; then
  # A few connections are also dropped on purpose, so that there is always a
  # device that needs a ticket: without Redis, only those notice. A killed
  # worker drops enough by itself, and the times then are only about that.
  drops=2
  if [ "$failure" = worker ]; then drops=0; fi
  extra="--reconnect --drop-per-sec ${DROP_PER_SEC:-$drops} --drain-secs ${DRAIN_SECS:-30}"
fi

# Restart counts of the release's pods, one "pod=count" per line.
restarts() {
  kubectl get pods -l "app.kubernetes.io/instance=$release" \
    -o jsonpath='{range .items[*]}{.metadata.name}={range .status.containerStatuses[*]}{.restartCount}{end}{"\n"}{end}' | sort
}

# The services may restart a few times while their dependencies start, and
# `helm install --wait` can return between two of those restarts. A restart
# during the run would drop every device connected to that pod, so wait until
# every pod is ready and none has restarted for 30 seconds.
settle_deadline=$((SECONDS + 300))
stable_since=$SECONDS
last=$(restarts)
while :; do
  sleep 5
  now=$(restarts)
  not_ready=$(kubectl get pods -l "app.kubernetes.io/instance=$release" \
    -o jsonpath='{range .items[*]}{range .status.containerStatuses[*]}{.ready}{"\n"}{end}{end}' | grep -c false || true)
  if [ "$now" != "$last" ] || [ "$not_ready" != 0 ]; then
    stable_since=$SECONDS
    last=$now
  elif [ $((SECONDS - stable_since)) -ge 30 ]; then
    echo "the services are ready and stable"
    break
  fi
  if [ "$SECONDS" -ge "$settle_deadline" ]; then
    echo "the services did not settle in 5 minutes:" >&2
    kubectl get pods -o wide >&2
    exit 1
  fi
done
before=$(restarts)

# The centre of the devices and of every alert. The default lies on the border
# of the shards tkrt (worker a) and tkrs (worker b), so each of the two
# workers in load-values.yaml gets about half of the devices.
lat=${LAT:-24.7852}
lon=${LON:-67.0011}

# Agents left from an earlier run would still have that run's token.
kubectl delete statefulset loadgen-agent --ignore-not-found --cascade=foreground --wait --timeout 2m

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
                --interval-ms $interval --setup-concurrency $setup --lat=$lat --lon=$lon --prepare-timeout-secs 900 $extra --json > /tmp/result.json
              code=\$?
              if [ -s /tmp/result.json ]; then echo "LOADGEN-RESULT \$(cat /tmp/result.json)"; fi
              exit \$code
          env:
            - name: LOADGEN_TOKEN
              valueFrom:
                secretKeyRef: { name: loadgen, key: token }
YAML

failure_made=yes
if [ -n "$failure" ]; then
  failure_made=no
  waited=$SECONDS
  until kubectl logs job/loadgen-conduct 2>/dev/null | grep 'starting every agent' > /dev/null; do
    if [ $((SECONDS - waited)) -ge 1200 ] ||
      [ "$(kubectl get job loadgen-conduct -o jsonpath='{.status.failed}')" = 1 ]; then
      echo "the agents did not start" >&2
      break
    fi
    sleep 1
  done
  sleep "${FAIL_AFTER_SECS:-20}"
  # Without the job still running, the failure would prove nothing.
  if [ -z "$(kubectl get job loadgen-conduct -o jsonpath='{.status.succeeded}{.status.failed}')" ] &&
    RELEASE=$release bash "$here/fail.sh" "$failure" | tee "$out.failure"; then
    failure_made=yes
  fi
fi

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

# A pod that restarted during the run explains missing deliveries.
restarted=$(comm -13 <(echo "$before") <(restarts) | cut -d= -f1)
if [ -n "$restarted" ]; then
  echo "restarted during the run: $(echo "$restarted" | tr '\n' ' ')" >&2
  echo "RESTARTED-DURING-RUN $(echo "$restarted" | tr '\n' ' ')" >> "$out.log"
fi
grep '^LOADGEN-RESULT ' "$out.log" | tail -1 | sed 's/^LOADGEN-RESULT //' > "$out" || true
grep -v '^LOADGEN-RESULT ' "$out.log" || true
if [ ! -s "$out" ]; then
  echo "the run produced no result" >&2
  exit 1
fi
echo "result written to $out"
if [ "$failure_made" = no ]; then
  echo "the failure ($failure) was not made, or its replacement did not come up" >&2
  exit 1
fi
