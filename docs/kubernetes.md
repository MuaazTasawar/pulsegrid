# Kubernetes (Helm chart)

[← Back to the README](../README.md) · [All docs](README.md)

The chart in [`deploy/helm/pulsegrid`](../deploy/helm/pulsegrid) runs the coordinator and the fanout workers on Kubernetes 1.27 or newer. CI installs it in a [kind](https://kind.sigs.k8s.io) cluster on every push and checks the release end to end (see [CI](#how-ci-tests-the-chart)).

- [What the chart creates](#what-the-chart-creates)
- [Install](#install)
- [Worker groups and shards](#worker-groups-and-shards)
- [Reaching the workers from outside](#reaching-the-workers-from-outside)
- [Secrets](#secrets)
- [Checking a release](#checking-a-release)
- [Upgrades and rollbacks](#upgrades-and-rollbacks)
- [How CI tests the chart](#how-ci-tests-the-chart)
- [Limits](#limits)

## What the chart creates

| Resource | Notes |
|---|---|
| Coordinator `Deployment` and `Service` | Stateless, 2 replicas by default, with a `PodDisruptionBudget` and an optional CPU `HorizontalPodAutoscaler`. Migrations run at startup; sqlx takes a lock, so replicas starting together do not race |
| One worker `Deployment` and `Service` per **worker group** | Exactly one pod per group, `Recreate` strategy, so the old pod releases its shard leases before the new one asks for them |
| One `StatefulSet` and headless `Service` per **worker pool** | Any number of pods sharing the pool's shards; an optional KEDA `ScaledObject` scales them on connections |
| `Secret` | JWT secret, operator keys and the Postgres, Redis and NATS URLs, unless `secrets.existingSecret` names one you manage |
| `ServiceAccount` | No API token is mounted: the services never call the Kubernetes API |
| `Ingress` (optional) | One host for the coordinator, one per worker group and one per possible pool pod (each with its own `Service`); only `/connect/` is published on worker hosts |
| `ServiceMonitor` (optional) | For the Prometheus Operator. Without it, pods carry `prometheus.io/scrape` annotations |
| Postgres, Redis and NATS (optional) | `devDependencies.enabled`: one pod each, **no persistence**, for development and CI only |
| `helm test` pod | See [Checking a release](#checking-a-release) |

Every PulseGrid pod runs as the unprivileged user 10001 with a read-only root filesystem, no capabilities and the `RuntimeDefault` seccomp profile. Probes: `/health` for startup and liveness, `/ready` for readiness (a worker is not ready until it holds its leases and is subscribed to every shard).

## Install

Postgres 16, Redis 7 and NATS 2 with JetStream must already be running; the chart does not run them in production.

```bash
helm install pulsegrid deploy/helm/pulsegrid \
  --namespace pulsegrid --create-namespace \
  --set image.tag=sha-<short commit> \
  --set secrets.jwtSecret="$(openssl rand -hex 32)" \
  --set secrets.operatorApiKeys="alice:$(openssl rand -hex 32)" \
  --set secrets.databaseUrl=postgres://pulsegrid:PASSWORD@db.example.internal:5432/pulsegrid \
  --set secrets.redisUrl=redis://redis.example.internal:6379 \
  --set secrets.natsUrl=nats://nats.example.internal:4222
```

`environment` defaults to `production`, so the services refuse placeholder or short secrets. Pin `image.tag` to a `sha-<commit>` tag: it is what a rollback goes back to. Every other setting is in [`values.yaml`](../deploy/helm/pulsegrid/values.yaml), with a comment, and maps onto the variables in [Configuration](configuration.md). Anything not covered there can be passed through `config.extraEnv`, `coordinator.extraEnv` or `workers.extraEnv`.

To try it on a laptop with everything inside the cluster:

```bash
helm install pulsegrid deploy/helm/pulsegrid \
  --set environment=dev --set devDependencies.enabled=true \
  --set secrets.jwtSecret=dev-secret --set secrets.operatorApiKeys=dev-key
kubectl port-forward svc/pulsegrid-coordinator 8090
```

The values are checked before anything is created: a JSON schema (`values.schema.json`) rejects unknown settings, invalid shard prefixes and bad enum values, and the templates refuse a shard listed in two groups, a repeated group name and missing secrets.

## Worker groups and shards

A worker holds its shard prefixes exclusively, through a lease in Redis. The chart therefore does not scale a worker by replicas: it runs one pod per **group**, and you add capacity by splitting the prefixes over more groups.

```yaml
workers:
  groups:
    - name: a
      shards: [tkrt, tkrw]
    - name: b
      shards: [tkrs, tkrv]
```

A shard is the 4-character geohash prefix of a device's position ([Routing](routing.md)). A device whose shard no group holds can register, but gets no WebSocket ticket. Moving a prefix from one group to another is an upgrade that restarts both groups; devices reconnect and replay what they missed ([Operations](operations.md)).

Group names become part of resource and host names, so they are lowercase letters, digits and `-`, at most 16 characters.

## Worker pools and autoscaling

A **pool** is a set of identical workers that share a list of shards out among themselves ([ADR 0011](adr/0011-worker-pools-with-rendezvous-hashing.md)). Scale it like any StatefulSet, or let KEDA do it; the shards follow.

```yaml
workers:
  groups: []
  pools:
    - name: p
      shards: [tkr, tks]     # 64 shards: tkr0..tkrz and tks0..tksz
      replicas: 3
      autoscaling:           # optional; needs KEDA and Prometheus
        enabled: true
        minReplicas: 2
        maxReplicas: 10
        connectionsPerPod: 5000
        prometheusServerAddress: http://prometheus.monitoring:9090
```

- A pool entry of fewer than 4 characters stands for every shard under it; a pool has at most 1024 shards. No shard may be in a group and a pool, or in two pools; the chart refuses that.
- When a pod joins or leaves, only the shards that must move do. Their devices get `shard_moved`, reconnect to the new holder within a few seconds and are replayed what they missed. A pod that restarts keeps its name and takes the same shards back.
- A new pod is not ready until the pods that held its shards have handed them over, usually within a second.
- KEDA scales on `sum(pulsegrid_worker_pool_connections{pool="<name>"})` divided by `connectionsPerPod` (override with `autoscaling.query`). Scale-down is slow on purpose (`scaleDownStabilizationSecs`, default 10 minutes, then one pod per 2 minutes), because every step reconnects devices.
- `kubectl get --raw /api/v1/namespaces/<ns>/pods/<pod>:8081/proxy/ready` shows a pod's shards and the pool's member count; `pulsegrid_worker_pool_shards_held` summed over a pool should equal `pulsegrid_worker_pool_shards`.

## Reaching the workers from outside

Devices connect to the worker that holds their shard, at the URL the coordinator hands out with the ticket (`WORKER_PUBLIC_URL`). Per group, that URL is, in this order:

1. `workers.groups[].publicUrl`, when set;
2. with `ingress.enabled`, `ws://` or `wss://` (with `ingress.tls`) `<group>.<ingress.workerHostSuffix>`;
3. otherwise the group's in-cluster Service, which only clients inside the cluster can reach.

A pool's pods each need an address of their own, so the URL contains `{hostname}`, which each worker replaces with its pod name:

1. `workers.pools[].publicUrl`, when set (it must contain `{hostname}`);
2. with `ingress.enabled`, `wss://{hostname}.<ingress.workerHostSuffix>`: the chart renders one host and one `Service` per pod up to `maxReplicas` (or `replicas`), so your DNS needs a wildcard record for `*.<workerHostSuffix>`, and the TLS certificate must cover those hosts;
3. otherwise `ws://{hostname}.<pool service>.<namespace>.svc:<port>`, inside the cluster only.

With an ingress in front, set `coordinator.trustProxyHeaders=true` when the ingress controller sets `X-Forwarded-For`, so rate limits apply per client instead of to the controller (the workers turn it on when the ingress is enabled). The ingress controller must allow WebSocket upgrades and long-lived connections; for ingress-nginx raise `nginx.ingress.kubernetes.io/proxy-read-timeout` and `proxy-send-timeout` through `ingress.annotations`.

## Secrets

Either give the values (`secrets.*`) and the chart creates a `Secret`, or create one yourself and set `secrets.existingSecret`. It needs these keys:

| Key | Used by |
|---|---|
| `jwt-secret` | coordinator |
| `operator-api-keys` | both ([format and roles](configuration.md)) |
| `database-url` | coordinator |
| `redis-url`, `nats-url` | both |
| `oidc-client-secret` | coordinator, only with `coordinator.sso.enabled` |

A changed chart-managed `Secret` restarts the pods (a checksum annotation), so they pick it up. With an existing `Secret`, restart them yourself: `kubectl rollout restart deployment -l app.kubernetes.io/instance=<release>`.

## Highly available dependencies

The chart does not run NATS, Redis or Postgres in production. Run them highly available with their own operators or charts, put their URLs in the chart's secret (`NATS_URL` listing every NATS server, `REDIS_URL` as `redis+sentinel://...`, `DATABASE_URL` at the primary's service) and set `config.natsStreamReplicas` (3 for a three-server NATS cluster). See [Operations](operations.md#highly-available-dependencies).

## Dashboard sign-in

Set `coordinator.sso.enabled=true` with `issuerUrl`, `clientId`, `redirectUrl` (`https://<dashboard host>/dashboard/auth/callback`, registered at the provider) and `roleMap` (`pg-ops=dispatcher,pg-admins=admin`, or `acme-ops=dispatcher@acme` for a role in one organisation), and the client secret in `secrets.oidcClientSecret`. The chart refuses to render if one of them is missing. Sessions are in Redis, so every coordinator replica accepts every session. What the settings mean is in [Configuration](configuration.md), and how sign-in is secured is in [Security](security.md).

## Checking a release

```bash
helm test pulsegrid -n pulsegrid --logs
```

The test pod checks that the coordinator and every worker group are ready, registers a device at `tests.lat`/`tests.lon`, asks for a WebSocket ticket (which needs a worker holding that shard) and deregisters the device again. With `tests.dispatchAlert=true` it also sends a 100 m `info` alert at that point; that is off by default because on a live release it would reach any real device standing there.

When registration is controlled (`coordinator.deviceEnrolment: key`, the default when `environment` is `production`), the test needs an [enrolment key](api.md#enrolment-keys) to register its device. Without one it checks readiness and that registration is refused, passes, and says that the remaining steps were skipped. To run them all, put a key in a secret and name it:

```bash
kubectl -n pulsegrid create secret generic pulsegrid-test-key --from-literal=enrolment-key=pgek_...
helm upgrade pulsegrid deploy/helm/pulsegrid -n pulsegrid --reuse-values --set tests.enrolmentKeySecret=pulsegrid-test-key
```

Each test run takes one of the key's places.

## Upgrades and rollbacks

```bash
helm upgrade pulsegrid deploy/helm/pulsegrid -n pulsegrid --reuse-values --set image.tag=sha-<new commit>
helm rollback pulsegrid -n pulsegrid       # back to the previous revision
```

Coordinators roll one at a time. Each worker group restarts with `Recreate`: its devices are disconnected for the few seconds the new pod takes to start, then reconnect and replay. Migrations only ever add, so an older image still runs against a newer schema.

## How CI tests the chart

The **Helm chart in kind** job in [`ci.yml`](../.github/workflows/ci.yml):

1. installs Helm and kind from their release downloads, pinned by SHA-256;
2. lints the chart with the CI values, with ingress, ServiceMonitor and autoscaling switched on, and with a KEDA-scaled pool behind the ingress ([`ci/autoscaling-values.yaml`](../deploy/helm/pulsegrid/ci/autoscaling-values.yaml));
3. checks that bad values are refused, and for the right reason (no secrets, a shard in two groups, a pool covering a group's shard, overlapping pools, a pool over 1024 shards, a pool URL without `{hostname}`, autoscaling without Prometheus, no workers at all, an invalid prefix, an unknown environment);
4. builds the image and loads it into a kind cluster (the node image is pinned by digest);
5. installs the chart with [`ci/kind-values.yaml`](../deploy/helm/pulsegrid/ci/kind-values.yaml): two coordinators, two worker groups, a worker pool of 32 shards on two pods, in-cluster dependencies;
6. runs `helm test` with an alert dispatch;
7. port-forwards the coordinator and both workers and runs [`scripts/smoke.ps1`](../scripts/smoke.ps1): register, ticket, WebSocket, alert, delivery;
8. restarts one worker group and runs `helm test` again, to show its shards are handed over cleanly;
9. scales the pool to 3, 1 and 2 pods and deletes one pod, and after each step checks with [`ci/check-pool.sh`](../deploy/helm/pulsegrid/ci/check-pool.sh) that every pod is ready and every shard is held exactly once. KEDA itself is not installed in kind; its `ScaledObject` is only rendered and linted.

On failure it prints the pods, events, descriptions and logs.

## Limits

- **A hot shard cannot be split**, because a shard is the unit a worker holds; a pool balances the number of shards per pod, not their load.
- **Pool pods must be reachable one by one** from wherever devices are (see above); a single load-balanced address in front of a pool does not work, since a device must reach the pod that holds its shard.
- **Postgres, Redis and NATS are not part of a production install.** Use managed services or operators built for them; `devDependencies` has no persistence and no redundancy.
- **Rate limits are per coordinator pod**, so the effective limit is the configured one times the number of replicas.
- **No `NetworkPolicy` is included.** If your cluster enforces them, allow the pods to reach Postgres, Redis and NATS, and allow ingress to the coordinator and to `/connect` on the workers.
