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
| **Postgres unreachable** | An alert is saved before it is published, so dispatch fails as a whole with a 5xx within the pool's 5 s acquire timeout and nothing is sent; registration fails the same way. Open sockets are unaffected. When Postgres is back, the pool reconnects without a restart (covered by `outage_test`). |
| **No JetStream stream captures the subject** | The durable publish fails fast instead of hanging (covered by `redis_nats_test`). |
| **One shard fails, others succeed** | Shards are attempted independently, so the others are still delivered. |
| **Audit write fails after a successful publish** | Logged as an error; delivery is not rolled back. |
| **Slow or stalled WebSocket client** | Its bounded queue fills; further alerts to **that device** are dropped (`dropped` counter in the telemetry). Other devices are unaffected. |
| **Device offline or reconnecting when an alert is sent** | It does not get the live push, but the alert is stored in JetStream. On reconnect the worker replays what the device missed: the alerts after its acknowledgement cursor (or the last five minutes for a new device) whose circle contains it, newest `REPLAY_MAX_ALERTS`, within `ALERT_STREAM_MAX_AGE_SECS`. Covered by `replay_test`. |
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
| **Postgres, Redis or NATS down** | The coordinator reports not ready on `/ready` (`503`, naming the dependency) and ready again once it is back. The tests stop each one for a few seconds; much longer outages, and NATS losing its stored stream, are not tested. |
| **Graceful shutdown** | Both binaries handle Ctrl+C and SIGTERM. The worker closes its sockets, waits up to 15 s, and releases its leases. |

**Delivery semantics:**

- **Live delivery is best effort.** A device with a full queue, or no connection, does not get the live push.
- **Replay recovers misses** when the device reconnects, as long as the alert is still in the stream and within the replay limit.
- **There is no exactly-once promise.** The tests check that an acknowledged alert is not sent again and that exactly the missed one is, but the protocol does not guarantee it under every failure.
- **Durability rests on one NATS server** in the provided Compose files.

---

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
| coordinator | `operator action` (and `operator action NOT written to the audit trail` at `ERROR`) | `operator`, `action`, `target`, `outcome` |
| coordinator | `subscribed to delivery telemetry`, `retention sweep` | |
| both | warnings for degraded dependencies (presence, cursor writes, slow database pool) | error details |

The coordinator adds an `x-request-id` header (generated or passed through) to every response, and the id appears on the access-log line, for correlation.

### Metrics (Prometheus text format)

Both binaries serve `/metrics`. The worker exposes the live connection gauge plus counters for connects, refused connects by reason, acknowledgements and replay activity; the coordinator exposes HTTP request metrics, dispatch metrics, admin counters and audit counters (`pulsegrid_audit_entries_written_total`, `pulsegrid_audit_write_failures_total`, which should stay at zero). Metrics are intentionally hand-rolled (no metrics crate) to keep the dependency surface small; the exact names are in `crates/*/src/metrics.rs`.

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
