# Operations

[← Back to the README](../README.md) · [All docs](README.md)

How the system behaves when a dependency fails, what it logs and measures, and how to run more than one worker. For a production deployment see [`deploy/PRODUCTION.md`](../deploy/PRODUCTION.md).

- [Reliability & Failure Behavior](#reliability--failure-behavior)
- [Observability](#observability)
- [Scaling Out: Running Multiple Workers](#scaling-out-running-multiple-workers)

## Reliability & Failure Behavior

| Scenario | Behavior |
|---|---|
| **NATS unreachable during dispatch** | Every shard is published **in parallel**, each durable publish bounded by a **3 s timeout** (publish + server acknowledgement), so an outage costs one timeout, not one per shard. Failed shards are collected into `failed_shards`; the API returns **`207`** rather than hanging or aborting. Device sockets stay open. When NATS is back, the coordinator and the worker reconnect by themselves, the worker's shard subscriptions come back, and alerts reach the devices that stayed connected (covered by `outage_test`). |
| **Only a worker loses NATS** | Alerts are still accepted, but this worker does not receive them, and its devices, whose sockets stay open, would not know to ask. Once the worker is connected again it reads what was stored for its shards since the last alert it saw, and sends its devices what they missed, one alert every 20 ms so that no queue overflows. It reads a second time 2 s later, because in a cluster the other servers hear of the restored subscription a moment later. `pulsegrid_worker_alerts_caught_up_total` counts these (covered by `outage_test`). |
| **NATS loses its stored alerts** | Both services make the alert stream again within about a second of reconnecting; until then dispatches answer `207`. Alerts already delivered are not affected. Those a device had not received are gone with the stream, so run NATS on persistent storage, or as a [cluster](#highly-available-dependencies) (covered by `outage_test`). |
| **Postgres unreachable** | An alert is saved before it is published, so dispatch fails as a whole with a 5xx within the pool's 5 s acquire timeout and nothing is sent; registration fails the same way. Open sockets are unaffected. When Postgres is back, the pool reconnects without a restart (covered by `outage_test`). |
| **No JetStream stream captures the subject** | The durable publish fails fast instead of hanging (covered by `redis_nats_test`). |
| **One shard fails, others succeed** | Shards are attempted independently, so the others are still delivered. |
| **Audit write fails after a successful publish** | Logged as an error; delivery is not rolled back. |
| **Slow or stalled WebSocket client** | Its bounded queue fills; further alerts to **that device** are dropped (`dropped` counter in the telemetry). Other devices are unaffected. |
| **Device offline or reconnecting when an alert is sent** | It does not get the live push, but the alert is stored in JetStream. On reconnect the worker replays what the device missed: the alerts after its acknowledgement cursor (or the last five minutes for a new device) whose circle contains it, newest `REPLAY_MAX_ALERTS`, within `ALERT_STREAM_MAX_AGE_SECS`. Covered by `replay_test`. |
| **A replay cannot read the stream or the cursor** | It is tried again with pauses that double from 250 ms to 15 s, until it succeeds or the device disconnects. Each failed try is logged (`replay read failed`) and counted. Receiving fewer stored messages than the stream announced counts as a failure too. The connection gets live alerts meanwhile, and `replay_complete` only once the replay is done (covered by `replay_test`, which freezes NATS). |
| **An alert is updated or cancelled while a device is away** | On reconnect it is sent only what still applies: the newest revision, or the cancellation, within `ALERT_STREAM_MAX_AGE_SECS`. A device that has moved to a shard the alert did not target does not hear of it; an expiry limits how long that matters. Covered by `lifecycle_test`. |
| **An update or cancellation fails for some shards** | It is saved and answers `207` with `failed_shards`. Send it again; repeating a cancellation keeps the first time and reason. |
| **Publisher and NATS server clocks disagree** | Replay reads the stream from 60 s before the cursor and makes the exact cut on the alert's own `created_at`, so an alert is not skipped (covered by `redis_nats_test`). |
| **Redis unavailable** | Dispatch and live delivery do not need Redis: alerts still reach connected devices. Device requests are refused with `503`, because the revocation list cannot be checked (fail closed), and so are WebSocket upgrades. When Redis is back, tickets and new connections work again without a restart (covered by `outage_test`). |
| **Redis loses its data** | Tickets, presence and cursors are short-lived and rebuilt; the worker re-claims its shard leases on the next renewal (every `SHARD_LEASE_TTL_SECS / 3`), and each ticket request re-publishes the device's location. Revocations are also kept in Postgres, so a revoked device stays locked out (covered by `outage_test`). |
| **Redis unavailable for presence or the replay cursor** | Logged as warnings; the connection continues. Presence is for visibility, and a cursor that cannot be written only means a possible repeat on the next replay. |
| **Worker stopped gracefully (deploy)** | All sockets are closed with a proper Close frame, shard leases are released, and a replacement worker (new port allowed) can claim the shards at once. Devices ask for a new ticket and are sent to the new address. An alert sent while no worker was running is replayed to the device by the new worker (covered by `resilience_test`). |
| **Worker crashes** | Its sockets drop. Its leases expire after `SHARD_LEASE_TTL_SECS` (default 30 s) and presence records within 60 s. Until the lease expires, tickets still name the dead worker's address, so reconnects fail and should be retried. |
| **No worker leases a device's shard** | `POST /devices/ws-ticket` answers with `ws_url: null`; the device retries later (covered by `resilience_test`). |
| **Same device connects twice** | The newer connection replaces the older one, and the older one's cleanup can no longer remove the newer one's registration. |
| **Silent connection** | A connection that sent nothing (not even a pong) for 90 s is closed. |
| **Client closes the socket** | The worker answers the close handshake (it gives its writer up to 1 s to send the Close reply), stores the last pending acknowledgement, and cleans up the registry and presence record, but only if they still belong to this connection. |
| **Device revoked while connected** | The device receives `{"type":"revoked"}` and is disconnected; its token no longer buys a ticket (covered by `security_test`). |
| **Postgres, Redis or NATS down** | The coordinator reports not ready on `/ready` (`503`, naming the dependency) and ready again once it is back. The tests stop each one for a few seconds, and the [failure runs](benchmarks.md#failures-under-load) kill one under load; much longer outages are not tested. |
| **A dependency is not up when a service starts** | The service waits for it, logging `waiting for a dependency` with the cause at each try, for up to `STARTUP_WAIT_SECS` (default 60) in all, and then exits with an error that names it. A refused login or an invalid URL is not waited for (covered by `outage_test`). |
| **One NATS server of a cluster dies** | With `NATS_URL` listing the cluster's servers and `NATS_STREAM_REPLICAS=3`, the other servers elect a new leader for the alert stream within seconds and the services' clients move to a live server. Dispatches in that window may answer `207` and are retried by the operator; nothing the stream had acknowledged is lost (covered by `ha_test`, which kills the server leading the stream). |
| **The Redis master dies (Sentinel)** | With `REDIS_URL=redis+sentinel://...`, requests that need Redis fail fast with `503` until Sentinel has promoted the replica (`down-after-milliseconds` plus the election). New connections then go to the new master, and a connection that saw the old master fail, or saw it come back as a read-only replica, is thrown away rather than reused (covered by `ha_test`). Writes the old master had not yet copied to the replica are lost, as with any asynchronous Redis replication; everything in Redis is either short-lived or rebuilt. |
| **The Postgres primary fails over** | `DATABASE_URL` points at an address that always leads to the primary. A lost connection, or a server that has turned read-only, answers `503` and makes the pool discard every connection made before it; a new connection that lands on a read-only server is refused. Once the new primary is reachable at that address, requests work again without a restart (covered by `ha_test`, which kills the primary and even points the address at the replica before promoting it). |
| **Graceful shutdown** | Both binaries handle Ctrl+C and SIGTERM. The worker closes its sockets, waits up to 15 s, and releases its leases. |

**Delivery semantics:**

- **Live delivery is best effort.** A device with a full queue, or no connection, does not get the live push.
- **Replay recovers misses** when the device reconnects, as long as the alert is still in the stream and within the replay limit.
- **There is no exactly-once promise.** The tests check that an acknowledged alert is not sent again and that exactly the missed one is, but the protocol does not guarantee it under every failure.
- **Durability rests on one NATS server** in `docker-compose.yml`. `docker-compose.ha.yml` runs three, with every alert stored on all three; see [Highly available dependencies](#highly-available-dependencies).

---

## Highly available dependencies

Each dependency can run as a group of servers, so that losing one does not stop alerts. Nothing else changes in the services: they are told where the group is.

| Dependency | Setting | What to run |
|---|---|---|
| **NATS** | `NATS_URL=nats://n1:4222,nats://n2:4222,nats://n3:4222` and `NATS_STREAM_REPLICAS=3` on **both** services | A NATS cluster of three servers (five to survive two losses) with JetStream on each. The alert stream is kept on that many servers and survives the loss of a minority. Changing `NATS_STREAM_REPLICAS` later is applied to the existing stream at the next start. |
| **Redis** | `REDIS_URL=redis+sentinel://[user:password@]s1:26379,s2:26379,s3:26379/<master>[/<db>]` | A master, one or more replicas and three Sentinels (quorum 2). The password is the master's; the Sentinels are reached without one. |
| **Postgres** | `DATABASE_URL` pointing at the primary's address | A primary with streaming replicas and a failover manager that moves one address to the new primary: Patroni with HAProxy, CloudNativePG (its `-rw` service), or a managed database's writer endpoint. Asynchronous replication can lose the last moments of writes in a failover; use synchronous replication where that matters. |

`docker-compose.ha.yml` runs NATS and Redis this way on one machine, for trying it out:

```powershell
docker compose -f docker-compose.yml -f docker-compose.ha.yml up -d --build
```

On Kubernetes, run the dependencies with their own operators or charts (the NATS chart with `cluster.enabled`, a Redis chart with Sentinel, CloudNativePG), set the three URLs in the chart's secret and `config.natsStreamReplicas`. [Decision record](adr/0013-highly-available-dependencies.md).

## Observability

### Logging

Structured `tracing` logs, controlled by `RUST_LOG` (default `info`); `LOG_FORMAT=json` gives one JSON object per line. Key events:

| Component | Event | Fields |
|---|---|---|
| worker | `alert fanned out to shard` | `shard`, `alert_id`, `delivered`, `dropped`, `filtered_out`, `broadcast_duration_us` |
| worker | `device connected` / `device disconnected` | `device_id`, `shard`, `connections` |
| worker | `replayed missed alerts` | `device_id`, `replayed` |
| worker | `closing a silent connection`, `connection refused` | `device_id`, reason |
| worker | `starting fanout-worker`, `shard leases acquired`, `shard leases released` | `instance_id`, `shards`, `url`, `ttl_secs` |
| coordinator | one access-log line per request at `INFO` | `method`, `path`, `request_id`, `operator` (operator endpoints), `latency`, `status` |
| coordinator | `operator action` (and `operator action NOT written to the audit trail` at `ERROR`) | `operator`, `role`, `action`, `target`, `outcome` |
| coordinator | `operator request refused` at `WARN` (expired key, or role too low) | `operator`, `role`, `required`, `target`, `outcome` |
| both | `operator keys loaded`; at startup an `ERROR` per expired key and a `WARN` per key expiring within 14 days | `operators`, `operator`, `expired_at` / `expires_at` |
| coordinator | `subscribed to delivery telemetry`, `retention sweep` | |
| both | warnings for degraded dependencies (presence, cursor writes, slow database pool) | error details |

The coordinator adds an `x-request-id` header (generated or passed through) to every response, and the id appears on the access-log line, for correlation.

### Metrics (Prometheus text format)

Both binaries serve `/metrics`. Metrics are hand-rolled (`crates/infra/src/metrics.rs`, no metrics crate) to keep the dependency surface small. Labels are always bounded: route templates instead of raw paths, shard prefixes instead of device ids, a fixed list of methods.

| Metric | Service | Type | What it tells you |
|---|---|---|---|
| `pulsegrid_http_requests_total{method, route, status}` | coordinator | counter | Responses by method, route template (`/alerts/{id}`, or `unmatched` for 404s) and status class |
| `pulsegrid_http_request_duration_seconds{method, route}` | coordinator | histogram | Time to produce a response, per route |
| `pulsegrid_alert_dispatch_duration_seconds` | coordinator | histogram | Accepting an alert → published to every shard |
| `pulsegrid_alert_target_shards` | coordinator | histogram | Shards one alert was routed to |
| `pulsegrid_alerts_dispatched_total`, `pulsegrid_alerts_updated_total`, `pulsegrid_alerts_cancelled_total` | coordinator | counter | Alerts sent, updated and cancelled |
| `pulsegrid_alerts_scheduled_total`, `pulsegrid_scheduled_alerts_sent_total` | coordinator | counter | Alerts accepted for later, and scheduled alerts published to every shard when due. A growing gap between them, beyond the alerts still waiting or cancelled, means scheduled alerts are not going out: look for `scheduled alert not published` and `cannot read scheduled alerts` in the coordinator logs |
| `pulsegrid_alerts_partial_total` | coordinator | counter | Alerts, updates and cancellations that missed at least one shard |
| `pulsegrid_alert_shards_published_total`, `pulsegrid_alert_shard_failures_total{shard}` | coordinator | counter | Shard publishes acknowledged, and failed ones by shard |
| `pulsegrid_audit_entries_written_total`, `pulsegrid_audit_write_failures_total` | coordinator | counter | Audit trail writes; failures should stay at zero |
| `pulsegrid_operator_key_lockout_timestamp_seconds{operator}` | coordinator | gauge | When an operator's last key expires (Unix time); operators with a key that never expires are not listed |
| devices, tickets, revocations, retention | coordinator | counter | `pulsegrid_devices_registered_total`, `pulsegrid_device_registrations_refused_total{reason}` (`missing` or `invalid` enrolment key), `pulsegrid_ws_tickets_issued_total`, `pulsegrid_admin_revocations_total`, `pulsegrid_retention_*` |
| `pulsegrid_ws_connections_current`, `pulsegrid_ws_connections_by_shard{shard}` | worker | gauge | Open WebSockets, in total and per shard |
| `pulsegrid_ws_connects_total`, `pulsegrid_ws_rejects_total{reason}` | worker | counter | Accepted and refused connections |
| `pulsegrid_worker_alert_delivery_lag_seconds` | worker | histogram | An alert's creation (or its update or cancellation) on the coordinator → queued on this worker's sockets: the whole path, including the database write and NATS. Contains any clock difference between the hosts |
| `pulsegrid_worker_broadcast_duration_seconds` | worker | histogram | Fanning one alert out to one shard's sockets |
| `pulsegrid_worker_alerts_{received,delivered,dropped,filtered_out}_total{shard}` | worker | counter | Per shard: alerts received, queued to sockets, skipped because a queue was full, devices outside the circle. Updates count as alerts |
| `pulsegrid_worker_cancellations_delivered_total` | worker | counter | Cancellations queued to sockets |
| `pulsegrid_worker_replay_duration_seconds` | worker | histogram | Time for a reconnect replay that completed |
| `pulsegrid_worker_replays_total`, `pulsegrid_worker_replayed_alerts_total`, `pulsegrid_worker_replay_failures_total` | worker | counter | Replays, alerts they sent, and failed attempts (each is tried again) |
| `pulsegrid_worker_lease_healthy`, `pulsegrid_worker_subscriptions_up` | worker | gauge | Shard leases held, NATS subscriptions active |
| `pulsegrid_worker_shards_held` | worker | gauge | Shards this worker holds right now |
| `pulsegrid_worker_pool_shards`, `pulsegrid_worker_pool_shards_held`, `pulsegrid_worker_pool_members`, `pulsegrid_worker_pool_connections` | worker | gauge, by `pool` | Pool mode: the pool's size, the shards this worker holds of it, the live members it sees, and its connections (the default autoscaling input) |
| `pulsegrid_worker_shard_handoffs_total` | worker | counter, by `event` | Pool mode: shards `claimed`, `released` to another member, or `lost` |
| `pulsegrid_build_info{version, commit}` | both | gauge | Always 1; shows which build runs where |
| `process_cpu_seconds_total`, `process_resident_memory_bytes`, `process_open_fds`, `process_threads`, `process_start_time_seconds` | both | | Standard process metrics, read from `/proc` (Linux only, except the start time) |

The commit in `pulsegrid_build_info` comes from the `PULSEGRID_COMMIT` build argument, which CI sets; a local build reports `unknown`.

**Alert rules and dashboard.** The production overlay runs Prometheus with the rules in `deploy/prometheus/alerts.yml` (each has a test in `alerts_test.yml`), Alertmanager, and Grafana with the dashboard in `deploy/grafana/dashboards/pulsegrid.json`. What each alert means, and how to reach Grafana, is in [`deploy/PRODUCTION.md`](../deploy/PRODUCTION.md#monitoring-and-alerts). `tests/metrics_contract_test.rs` fails if a rule or a dashboard panel uses a PulseGrid metric that the services do not export, or if a rule has no test.

### Health

`/health` (liveness) and `/ready` (readiness) exist on both services. The coordinator's `/ready` probes Postgres, Redis and NATS; the worker's reports whether its shard subscriptions are up. `scripts/bench.ps1` waits on them.

### The dashboard as a live view

`/dashboard` ([The dashboard](architecture.md#the-dashboard)) is the quickest way to see what the workers are doing: one report per shard per alert with delivered, dropped and filtered-out counts and the fan-out time.

---

## Scaling Out: Running Multiple Workers

The design intent is a fleet of workers, each leasing a disjoint slice of the geohash space. Service discovery and ownership are both in Redis:

```mermaid
flowchart LR
    subgraph Fleet
        A["worker A<br/>:8081<br/>leases tkrt, tkrw"]
        B["worker B<br/>:8082<br/>leases tkrs, tkrv"]
    end
    R[("Redis<br/>shard-worker:tkrt -> ws://a<br/>shard-worker:tkrs -> ws://b")]
    A -- "acquire and renew lease" --> R
    B -- "acquire and renew lease" --> R
    API["api-coordinator"] -- "lookup_shard(prefix) for tickets" --> R
    API -- "alerts.geo.tkrt" --> A
    API -- "alerts.geo.tkrs" --> B
```

Example on one machine (environment variables override `.env`):

```bash
# worker A
FANOUT_WORKER_PORT=8081 \
FANOUT_WORKER_SHARD_PREFIXES=tkrt,tkrw \
WORKER_PUBLIC_URL=ws://localhost:8081 \
cargo run -p fanout-worker

# worker B
FANOUT_WORKER_PORT=8082 \
FANOUT_WORKER_SHARD_PREFIXES=tkrs,tkrv \
WORKER_PUBLIC_URL=ws://localhost:8082 \
cargo run -p fanout-worker
```

In PowerShell, set the variables first (`$env:FANOUT_WORKER_PORT='8082'` and so on) and then run `cargo run -p fanout-worker`. `docker-compose.scale.yml` does the same with containers.

Rules to keep in mind:

- **Prefixes must be disjoint across workers, and the lease enforces it.** A worker that finds one of its prefixes already leased by another live worker refuses to start. The lease is renewed in the background and released on a graceful shutdown; after a crash it expires after `SHARD_LEASE_TTL_SECS`.
- Set **`WORKER_PUBLIC_URL`** to an address clients can actually reach; it is what tickets hand out.
- A device whose shard has no running worker gets `ws_url: null` and should retry.
- Coordinators are stateless; run as many as you need behind a load balancer.
- Workers do not need the JWT secret or Postgres: they trust tickets and the coordinator's Redis records.
