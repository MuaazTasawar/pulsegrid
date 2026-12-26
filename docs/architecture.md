# Architecture

[← Back to the README](../README.md) · [All docs](README.md)

The components, how a request travels through them, how the code is laid out, and what each crate does. The routing algorithm has [its own page](routing.md).

- [System Architecture](#system-architecture)
- [End-to-End Flows (Sequence Diagrams)](#end-to-end-flows-sequence-diagrams)
- [Repository Layout & Crate Dependency Graph](#repository-layout--crate-dependency-graph)
- [Component Deep Dive](#component-deep-dive)

## System Architecture

### High-level component diagram

```mermaid
flowchart TB
    subgraph Clients["Clients"]
        D1["Device A<br/>mobile / IoT"]
        D2["Device B"]
        D3["Device N"]
        OP["Alert Operator<br/>or upstream sensor system"]
        DASH["Dashboard<br/>(browser, operator key)"]
    end

    subgraph Control["Control Plane (stateless, horizontally scalable)"]
        API["api-coordinator<br/>Axum HTTP :8090<br/>- registration, tokens, WS tickets<br/>- location updates, revocation<br/>- alert dispatch<br/>- scheduled alerts<br/>- dashboard + SSE stream<br/>- retention sweep<br/>- per-IP rate limiting"]
    end

    subgraph Data["Shared Infrastructure"]
        PG[("PostgreSQL<br/>devices<br/>alerts<br/>alert_deliveries")]
        NATS{{"NATS + JetStream<br/>alerts.geo.PREFIX (durable)<br/>control.device.ID<br/>telemetry.delivery"}}
        REDIS[("Redis<br/>shard leases, tickets,<br/>device locations, revocations,<br/>presence, ack cursors, stats")]
    end

    subgraph Fanout["Fanout Plane (stateful, sharded by geohash prefix)"]
        W1["fanout-worker 1<br/>leases tkrt, tkrw<br/>ConnectionRegistry<br/>bounded queues, replay"]
        W2["fanout-worker 2<br/>leases tkrs, tkrv"]
        WN["fanout-worker N<br/>leases other prefixes"]
    end

    D1 -- "register, ws-ticket, token" --> API
    D2 -- "PUT /devices/location" --> API
    OP -- "POST /alerts (X-API-Key)" --> API
    DASH -- "SSE /dashboard/stream" --> API

    API -- "insert / query" --> PG
    API -- "tickets, locations,<br/>revocations, shard lookup" --> REDIS
    API -- "publish per shard,<br/>control messages" --> NATS
    NATS -- "telemetry.delivery" --> API

    W1 -- "lease, presence,<br/>cursors, stats" --> REDIS
    W2 --> REDIS
    WN --> REDIS

    NATS -- "alerts.geo.tkrt / tkrw" --> W1
    NATS -- "alerts.geo.tkrs / tkrv" --> W2
    NATS -- "other subjects" --> WN
    W1 -- "telemetry.delivery" --> NATS

    D1 <== "WebSocket<br/>/connect/DEVICE_ID?ticket=T" ==> W1
    D2 <== "WebSocket" ==> W2
    D3 <== "WebSocket" ==> WN
```

### Architecture in plain ASCII (for terminals and offline viewing)

```
                              +----------------------------+
   register / ticket /  ----> |       api-coordinator      | <----  POST /alerts
   location (device JWT)      | Axum, tokens, tickets,     |        (operator key)
                              | rate limits, dashboard     | <----  browser dashboard
                              +----+----------+-------+----+
                                   |          |       |
                          devices, |          |       | tickets, locations,
                          alerts,  |          |       | revocations,
                          audit    |          |       | shard lookup
                              +----v---+  +---v-----+ +v---------+
                              |Postgres|  |  NATS   | |  Redis   |
                              +--------+  |JetStream| +----^-----+
                                          +---+-----+      |
                       alerts.geo.<prefix>    |            | shard lease, presence,
                       one durable message    |            | ack cursor, stats
                       per shard              |            |
                         +--------------------+---+--------+-----------+
                         |                        |                    |
                   +-----v-------+         +------v------+       +-----v-------+
                   |fanout-worker|         |fanout-worker|       |fanout-worker|
                   | tkrt, tkrw  |         | tkrs, tkrv  |       |     ...     |
                   | sockets in  |         |             |       |             |
                   | the circle  |         |             |       |             |
                   +-----+-------+         +------+------+       +------+------+
                         | WebSocket              | WebSocket           | WebSocket
                      devices                  devices               devices
```

### Plane separation

| Plane | State | Scaling model | Failure impact |
|---|---|---|---|
| **Control** (`api-coordinator`) | Stateless; all state in Postgres/Redis/NATS | Add replicas behind any load balancer | A replica dying loses nothing |
| **Fanout** (`fanout-worker`) | Stateful: live sockets in process memory, shard leases in Redis | Partition by shard prefix; add workers and give them disjoint prefixes | A worker dying drops its sockets until clients reconnect; its leases expire and a replacement can claim the shards |
| **Data** (Postgres, Redis, NATS) | Durable (Postgres, JetStream file storage) or short-lived (Redis keys with TTLs) | Standard scaling for each | See [Reliability & Failure Behavior](operations.md#reliability--failure-behavior) |

---

## End-to-End Flows (Sequence Diagrams)

### Device registration

```mermaid
sequenceDiagram
    autonumber
    participant C as Client device
    participant API as api-coordinator
    participant PG as PostgreSQL
    participant R as Redis

    C->>API: POST /devices/register {lat, lon}
    Note over API: per-IP rate limit (default 5/s, burst 10)
    API->>API: validate range, Location::new
    API->>API: Device::register -> geohash(7), shard_prefix(4)
    API->>PG: INSERT INTO devices
    API->>R: store the device's location record (shard, lat, lon)
    API->>API: issue device token (HS256 or EdDSA)
    API-->>C: 200 {device_id, token, shard_prefix, ...}
```

The token expires (after 30 days by default). A device renews it before that with `POST /devices/token`. The [JavaScript client](../clients/js/README.md) does this, and the steps below, for an app.

The device's **location record in Redis** is what the worker later trusts when the device connects; the client never tells the worker where it is.

### Getting a ticket and opening the WebSocket

```mermaid
sequenceDiagram
    autonumber
    participant C as Client device
    participant API as api-coordinator
    participant R as Redis
    participant W as fanout-worker

    C->>API: POST /devices/ws-ticket (Authorization: Bearer token)
    API->>API: verify token, check revocation
    API->>R: store a one-time ticket for this device (TTL 30 s)
    API->>R: look up which worker leases the device's shard
    R-->>API: worker URL (or none)
    API-->>C: {ws_url, ticket, shard_prefix}  (ws_url is null if no worker)
    C->>W: GET /connect/DEVICE_ID?ticket=T (Upgrade)
    W->>R: consume the ticket (single use)
    alt ticket unknown, expired or already used
        W-->>C: 401
    else ticket was issued for another device
        W-->>C: 403
    else device revoked
        W-->>C: 401
    else no location record for the device
        W-->>C: 409
    else this worker does not own the shard, or the client's shard hint is stale
        W-->>C: 421
    else accepted
        W-->>C: 101 Switching Protocols
        W->>W: register in ConnectionRegistry, start the replay task
        W->>R: presence record, refreshed by a heartbeat
    end
```

### Alert dispatch and fanout (the main event)

```mermaid
sequenceDiagram
    autonumber
    participant Op as Operator
    participant API as api-coordinator
    participant PG as PostgreSQL
    participant N as NATS JetStream
    participant W1 as fanout-worker (leases shard A)
    participant W2 as fanout-worker (leases shard B)
    participant D as Devices in the circle

    Op->>API: POST /alerts {lat, lon, radius_meters, severity, title, message} + X-API-Key
    Note over API: operator key check, then per-IP rate limit (default 2/s, burst 5)
    API->>API: validate, Alert::new
    API->>PG: INSERT INTO alerts
    API->>API: shard_prefixes_for_radius(center, radius) -> [A, B, ...]
    par every target prefix, independently
        API->>N: durable publish to alerts.geo.PREFIX (3 s timeout)
        alt stored by JetStream
            API->>PG: write the shard's audit row (alert_deliveries)
        else failed or timed out
            API->>API: add PREFIX to failed_shards
        end
    end
    API-->>Op: 200 (all published) or 207 (some failed) + per-shard result + failed_shards
    N-->>W1: alerts.geo.A
    N-->>W2: alerts.geo.B
    W1->>W1: sockets of shard A inside the circle -> try_send to each bounded queue
    W2->>W2: same for shard B
    W1-->>D: WebSocket binary frame (JSON alert)
    W2-->>D: WebSocket binary frame (JSON alert)
    W1->>N: telemetry.delivery {delivered, dropped, filtered_out, duration}
    N-->>API: telemetry (relayed to dashboards over SSE)
```

### Location update and shard migration

```mermaid
sequenceDiagram
    autonumber
    participant C as Client device
    participant API as api-coordinator
    participant PG as PostgreSQL
    participant R as Redis
    participant N as NATS
    participant W as fanout-worker

    C->>API: PUT /devices/location (Authorization: Bearer token) {lat, lon}
    API->>PG: load the device, compare the new shard_prefix with the old one
    API->>PG: UPDATE devices SET lat, lon, geohash, shard_prefix, last_seen
    API->>R: update the device's location record
    alt shard changed
        API->>N: control.device.ID {"type":"shard_changed", shard_prefix, ws_url}
        N-->>W: control message
        W-->>C: text frame shard_changed, then the socket is closed
        API-->>C: {shard_prefix, shard_changed: true, ws_url}
        Note over C: reconnect through the ticket flow to the new worker
    else same shard
        API->>N: control.device.ID {"type":"location_updated", lat, lon}
        N-->>W: control message
        Note over W: the worker updates its own record so alerts are<br/>filtered by the device's real position, nothing is sent to the device
        API-->>C: {shard_prefix, shard_changed: false}
    end
```

### Reconnect and replay

```mermaid
sequenceDiagram
    autonumber
    participant D as Device
    participant W as fanout-worker
    participant R as Redis
    participant N as NATS JetStream

    D->>W: connect (ticket flow as in 5.2)
    W->>R: read the device's ack cursor
    Note over W: no cursor (new device): use "five minutes ago"
    W->>N: short-lived consumer on alerts.geo.PREFIX, starting 60 s before the cursor
    N-->>W: stored alerts
    Note over W,N: a failed read is tried again while the device stays connected
    W->>W: after the cursor: newest revision of each alert whose circle contains the device,<br/>not expired or cancelled, newest REPLAY_MAX_ALERTS, oldest first
    W-->>D: binary frames, one per replayed alert
    W-->>D: text alert_cancelled, one per cancellation
    W-->>D: text {"type":"replay_complete","replayed":N}
    D->>W: text {"type":"ack","alert_id":"...","created_at":"..."}
    W->>R: advance the cursor (first ack at once, later ones batched)
```

The 60-second margin exists because an alert's `created_at` comes from the coordinator's clock while JetStream orders by the server's clock; the exact cut is made on `created_at` (or `updated_at`, `cancelled_at`) afterwards.

### Revocation

```mermaid
sequenceDiagram
    autonumber
    participant Op as Operator
    participant API as api-coordinator
    participant PG as Postgres
    participant R as Redis
    participant N as NATS
    participant W as fanout-worker
    participant D as Device

    Op->>API: POST /admin/devices/ID/revoke (X-API-Key)
    API->>PG: set devices.revoked_at (the durable record)
    API->>R: mark the device revoked (the fast check, until its token would have expired)
    API->>N: control.device.ID {"type":"revoked"}
    API-->>Op: 204
    N-->>W: control message
    W-->>D: text {"type":"revoked"}, then Close
    D->>API: POST /devices/ws-ticket
    API-->>D: 401 (the token no longer works)
```

### WebSocket connection lifecycle (worker side)

```mermaid
stateDiagram-v2
    [*] --> Authorizing: GET /connect/{id}?ticket=
    Authorizing --> Refused: 401 / 403 / 409 / 421 / 503
    Authorizing --> Connected: 101 Switching Protocols
    Connected --> Connected: replay task sends missed alerts, then replay_complete
    Connected --> Connected: alert in the queue -> binary frame
    Connected --> Connected: cancellation in the queue -> text frame
    Connected --> Connected: ack from the device -> replay cursor
    Connected --> Connected: ping every 25 s, presence refresh every 20 s
    Connected --> Closing: client Close or socket error
    Connected --> Closing: no frame for 90 s
    Connected --> Closing: control message (revoked, shard_changed) or worker shutdown
    Closing --> [*]: answer the close handshake, flush the pending cursor, deregister
    Refused --> [*]
```

---

## Repository Layout & Crate Dependency Graph

```
pulsegrid/
├── README.md                     # overview and getting started
├── CONTRIBUTING.md               # how to build, test and propose a change
├── SECURITY.md                   # how to report a vulnerability
├── CHANGELOG.md                  # what changed, milestone by milestone
├── LICENSE                       # MIT
├── docs/                         # these pages; docs/adr/ holds the architecture decision records, docs/media/ the pictures and the demo video
├── Cargo.toml                    # workspace root, shared [workspace.dependencies]
├── Cargo.lock
├── rust-toolchain.toml           # pins the Rust version (1.97) for local builds, CI and Docker
├── Dockerfile                    # multi-stage build -> both service binaries, non-root runtime
├── docker-compose.yml            # postgres + redis + nats (+ the two services)
├── docker-compose.scale.yml      # overlay: coordinator + two CPU-limited workers (used by bench.ps1)
├── .env.example                  # host-side (cargo run) configuration template
├── .env.docker.example           # container-side configuration template
├── migrations/                   # SQL migrations, embedded into the coordinator binary
├── docker-compose.prod.yml       # overlay: single-server production (Caddy TLS, Prometheus, Alertmanager, backups)
├── .github/workflows/ci.yml      # lint, unit and property tests, integration tests, fuzzing, deployment files, Docker build
├── .github/workflows/audit.yml   # dependency advisories (cargo audit)
├── deploy/
│   ├── PRODUCTION.md            # step-by-step single-server production guide
│   ├── Caddyfile                # TLS edge proxy
│   ├── deploy.sh                # back up, pull, restart, health-check, roll back
│   ├── prometheus/, alertmanager/   # metrics scraping, alert rules and their tests, notifications
│   ├── grafana/                 # provisioned datasource and the PulseGrid dashboard
│   ├── backup/                  # Postgres backup and restore scripts
│   └── tests/                   # tests for the deploy and backup scripts
├── scripts/
│   ├── gen-secrets.ps1          # creates or updates .env with real secrets
│   ├── smoke.ps1                # register -> ticket -> socket -> alert -> delivery
│   ├── replay-smoke.ps1         # acknowledge, go offline, miss an alert, get only that one
│   ├── bench.ps1                # two-worker benchmark harness (one run)
│   ├── bench-repeat.ps1         # the same benchmark N times in a row
│   ├── bench-summary.ps1        # median, min, max and std dev across saved runs
│   └── fixtures/                # example request bodies for manual curl calls
├── bench-results/                # saved benchmark results (JSON, with machine details)
├── tests/                        # integration-tests crate (testcontainers)
│   ├── common/mod.rs            # harness: containers + in-process coordinator and worker
│   ├── alert_dispatch_test.rs, db_lifecycle_test.rs, redis_nats_test.rs
│   ├── e2e_fanout_test.rs, replay_test.rs, lifecycle_test.rs, security_test.rs, resilience_test.rs
│   └── outage_test.rs, audit_test.rs
├── fuzz/                         # cargo-fuzz targets (nightly, outside the workspace)
│   ├── fuzz_targets/            # client_frame, alert_payload, control_message, routing, operator_keys, device_token
│   └── seeds/                   # starting inputs for each target
└── crates/
    ├── domain/                   # pure logic, no I/O frameworks
    │   └── src/{alert,auth,device,errors,geo,protocol,lib}.rs
    ├── infra/                    # Postgres / Redis / NATS adapters
    │   └── src/{db,redis,nats,metrics,lib}.rs
    ├── api-coordinator/          # HTTP control plane
    │   ├── dashboard/{index.html,app.js,app.css}   # the live dashboard, embedded in the binary
    │   └── src/
    │       ├── main.rs, lib.rs, config.rs, errors.rs, metrics.rs
    │       ├── routes/{devices,alerts,admin,dashboard}.rs      # paths, auth layers, rate limits
    │       ├── handlers/{devices,alerts,admin,dashboard,ops}.rs
    │       ├── services/{device_service,alert_dispatch_service,
    │       │            audit_service,retention_service,telemetry_service}.rs
    │       ├── extractors/{auth_device,operator_auth}.rs       # device JWT, operator API key
    │       └── middleware/{request_id,rate_limit}.rs
    ├── fanout-worker/            # stateful WebSocket plane
    │   └── src/{main,lib,config,ws,subscriber,connection_registry,control,
    │            lease,replay,rate_limit,ops,metrics}.rs
    └── loadgen/                  # load generator
        └── src/main.rs
```

### Crate dependency graph

```mermaid
flowchart LR
    domain["domain<br/>(pure logic)"]
    infra["infra<br/>(Postgres, Redis, NATS)"]
    api["api-coordinator<br/>(bin + lib)"]
    worker["fanout-worker<br/>(bin + lib)"]
    loadgen["loadgen<br/>(bin + lib)"]
    tests["integration-tests"]

    infra --> domain
    api --> domain
    api --> infra
    worker --> domain
    worker --> infra
    loadgen --> domain
    tests --> domain
    tests --> infra
    tests --> api
    tests --> worker
    tests --> loadgen
```

**Why `domain` is I/O-free:** both binaries and the test suite depend on it without pulling in Axum, sqlx, or NATS. Token logic, the NATS subject names and the WebSocket control messages (`domain::protocol`) live there on purpose, so the coordinator and the worker can never disagree about a token's shape, a subject name or a JSON message.

**Why the services are libraries too:** `api-coordinator` and `fanout-worker` expose `build_state`, `build_router` and `start_background_tasks`, so `main.rs` stays a thin wrapper and the end-to-end tests can run the real services in-process.

### Layering inside `api-coordinator`

```mermaid
flowchart LR
    R["routes<br/>path + auth layer + rate limit"] --> H["handlers<br/>JSON in/out + validator"]
    H --> S["services<br/>business flow"]
    S --> I["infra repos and stores<br/>SQL / NATS / Redis"]
    R --> E["extractors and middleware<br/>device JWT, operator key,<br/>request id, rate limit"]
    H --> ER["errors<br/>AppError -> HTTP status"]
```

---

## Component Deep Dive

### `domain`: pure logic

| Module | Contents |
|---|---|
| `device.rs` | `Location` (validated lat/lon), `DeviceId` (UUID newtype), `Device` with `register()` and `update_location()` (the latter returns whether the shard changed) |
| `alert.rs` | `AlertId`, `AlertSeverity {Info, Warning, Critical}`, `Alert::new` (validates radius and non-empty title), `target_shard_prefixes()`, `contains(point)` (great-circle distance within the radius), `nats_subject_for_prefix()` |
| `geo.rs` | Encoding, shard prefix, BFS ring expansion, haversine, cell bounds and sizes, bounding boxes for the SQL circle queries |
| `auth.rs` | `TokenSigner` / `TokenVerifier` (HS256 with a shared secret, or Ed25519 from PEM keys, via `jsonwebtoken`), `new_ws_ticket`, `ApiKeys` (operator keys, constant-time comparison), `validate_secret_strength` (production refuses weak or placeholder secrets) |
| `protocol.rs` | The contract between coordinator and worker: NATS subject names, `ServerMessage` (control frames sent to devices), `ClientMessage` (acknowledgements), `DeliveryTelemetry` |
| `errors.rs` | `AppError` plus `is_client_error()` so edge crates map to 4xx vs 5xx without duplicating logic |

### `infra`: adapters

| Module | Contents |
|---|---|
| `db.rs` | `connect` (pooled), `run_migrations` (embedded), `DeviceRepository` (`insert`, `update_location`, `find_by_id`, `count_in_shard`, `count_in_shard_and_radius`, `list_in_circle`, `touch`, `delete`, `purge_inactive`, `count_all`), `AlertRepository` (`insert_alert`, `record_shard_delivery`, `get_alert`, `recent_alerts`, `list_deliveries`, `purge_older_than`). The circle queries use a bounding box (handling the antimeridian) plus an exact haversine test in SQL. |
| `redis.rs` | `ShardRegistry` (shard leases: acquire, refresh, release, `lookup_shard`), `WsTicketStore` (single-use tickets), `DeviceLocationStore` (the coordinator's record of where a device is), `RevocationStore`, `PresenceRegistry`, `AckCursorStore` (replay cursors that only move forward), `AlertStatsStore` (per-shard and total delivery counters). All on a `deadpool-redis` pool. |
| `nats.rs` | `connect`, `publish` (publish **and flush**, bounded by a **3 s timeout**), `ensure_alert_stream` (creates the `ALERTS` JetStream stream), `publish_durable` (waits for the server's acknowledgement), `replay_alerts` (short-lived consumer, clock-skew tolerant), `spawn_stream_keeper` (makes the stream again after NATS lost it), `publish_control`, `publish_telemetry` |
| `metrics.rs` | Small hand-rolled Prometheus text helpers (counters, gauges), shared by both services |

### `api-coordinator`: HTTP control plane

- **Routing, auth and rate limits.** Device routes are limited per client IP (registration 5/s burst 10, location 10/s burst 20 by default). Operator routes (alerts, admin, dashboard stream and device list) sit behind the `X-API-Key` check, and the rate limit is the **outer** layer so guessing keys is throttled too. Alert dispatch has its own tight limit (default 2/s, burst 5), via `tower_governor`.
- **Validation.** Request structs use `validator` (lat/lon ranges, radius `1..=500000`, title `1..=200` chars, message `1..=2000` chars), and the domain layer re-validates.
- **Error mapping.** `ApiError` wraps `AppError`: not found → 404, unauthorized → 401, forbidden → 403, conflict → 409, service unavailable → 503, other client errors → 400, everything else → 500 with a generic body (details are logged, not leaked).
- **Request IDs.** Middleware reads or generates `x-request-id`, echoes it on the response and puts it on the access-log line.
- **Graceful shutdown** on Ctrl+C / SIGTERM; the server is created with `ConnectInfo<SocketAddr>` so the rate limiter can see client IPs.
- **Startup order.** load config → connect Postgres and **run migrations** → connect NATS and **ensure the alert stream** → build the Redis pool → build the services → start background tasks (retention sweep, alert scheduler, telemetry feed) → serve. It fails fast if a dependency is unreachable.
- **Retention.** A sweep every `RETENTION_SWEEP_INTERVAL_MINUTES` deletes devices that have been inactive longer than `DEVICE_RETENTION_DAYS` alerts older than `ALERT_RETENTION_DAYS` (their delivery rows go with them) and operator audit entries older than `AUDIT_RETENTION_DAYS`.
- **Alert scheduler.** Every coordinator checks Postgres once a second for scheduled alerts that are due, claims them with `FOR UPDATE SKIP LOCKED` so each goes out once, publishes them like any other alert, and tries failed shards again every 5 seconds. See [ADR 0017](adr/0017-scheduled-alerts.md).
- **Telemetry feed.** One background task subscribes to `telemetry.delivery` and re-broadcasts each report in-process, so any number of dashboards can follow along without each one touching NATS. A dashboard that reads too slowly only loses its own events.

#### Dispatch behavior (`AlertDispatchService::dispatch`)

1. Validate and build the `Alert`; **persist it first** (`alerts` row).
2. Resolve target shard prefixes.
3. Serialize the alert **once** to JSON.
4. Publish to every prefix **in parallel** with a durable JetStream publish, each bounded by a 3 s timeout, so an outage costs one timeout rather than one per shard. On success write the shard's audit row; on failure add the prefix to `failed_shards`. One shard failing never stops the others.
5. Return `200` when `failed_shards` is empty, else **`207 Multi-Status`**.

### `fanout-worker`: the stateful WebSocket plane

**Startup:** bind the listener first (so a client that learns about the worker the moment its lease appears can already connect) → connect Redis and NATS and ensure the alert stream → **acquire the shard leases** (fails if another live worker holds one of them) → spawn the lease refresher, **one NATS subscriber task per owned prefix**, and the control-message subscriber → serve HTTP/WS.

**`ConnectionRegistry`:** a concurrent map of device id to connection, plus an index from shard prefix to devices. Each entry holds the device's position (for the circle test), a **connection id** that tells generations apart, and the sender half of a **bounded queue**. When the same device connects again, the new connection replaces the old one, and the old connection's cleanup can no longer remove the new one. The alert payload is built once and shared, not copied per device.

**Backpressure design.** Fanout uses **`try_send`**, never `send().await`. The loop runs inside the shared subscriber task, so awaiting one slow client would stall every other device. A full queue means *that one device drops this alert*, and the loop moves on. The shard's result (`delivered`, `dropped`, `filtered_out`) is logged and published as telemetry.

**Per-connection tasks** (spawned in `handle_socket`):

| Task | Job |
|---|---|
| **Writer** | The only task that writes to the socket. Sends alerts as binary frames, control messages as text frames, a WebSocket ping every 25 s, and answers the close handshake. A write that takes longer than 10 s ends the connection. |
| **Reader** | Reads acknowledgements (any frame, including a pong, counts as activity) and notices the client leaving. |
| **Heartbeat** | Every 20 s refreshes the Redis presence record. Closes a connection that has sent nothing for 90 s. |
| **Replay** | Sends the alerts and cancellations the device missed, then `replay_complete`, and ends. A read that fails is tried again, with growing pauses, for as long as the connection lasts. |

When the connection ends, the worker gives the writer up to 1 s to send its Close reply (aborting it immediately would reset the connection without a closing handshake), then aborts the tasks, writes the last pending acknowledgement, and cleans up the registry and the presence record, but only if they still belong to this connection.

**Acknowledgements and replay.** The first acknowledgement is written to Redis immediately; later ones are batched with the latest winning. An acknowledgement from the future is ignored and an older one never moves the cursor backwards. On connect the worker replays the alerts published for the shard after the device's cursor whose circle contains the device (see [Reconnect and replay](#reconnect-and-replay)).

**What the client receives:**

| Frame | Content |
|---|---|
| Binary | One alert as UTF-8 JSON: `id`, `center` (`lat`, `lon`), `radius_meters`, `severity`, `title`, `message`, `created_at`, and, if they apply, `expires_at`, `revision`, `updated_at` |
| Text | A control message: `{"type":"replay_complete","replayed":N}`, `{"type":"shard_changed","shard_prefix":"...","ws_url":"..."}`, `{"type":"shard_moved","shard_prefix":"..."}`, `{"type":"revoked"}` or `{"type":"alert_cancelled","alert_id":"...","cancelled_at":"..."}` |

**Graceful shutdown.** On SIGTERM or Ctrl+C the worker closes all sockets, waits up to 15 s for the server to finish, stops its tasks and **releases its shard leases**, so a replacement can claim the shards at once.

### `loadgen`: the load generator

Registers N devices scattered uniformly over a disc around a center point, gets a ticket for each and connects to **the `ws_url` the coordinator names** (so several workers are used correctly). It waits until every device has finished its connect-time replay, sends warm-up alerts that are excluded from the statistics, then the measured alerts, one every `--interval-ms`. It reports delivery counts, duplicates, per-worker connection counts and latency percentiles (HdrHistogram), for delivery and for `POST /alerts` itself. Latency is the time from just before the alert request is sent to the moment the frame is decoded on the device's socket, all on one monotonic clock. With `--json` it prints a single JSON object, which `scripts/bench.ps1` saves.

For runs larger than one machine, `loadgen agent` runs on each load machine and `loadgen conduct` drives them: every agent prepares its devices, they start together, each times only its own alerts on its own clock, and the conductor adds their HDR histograms and delivery counts together ([Across several machines](benchmarks.md#across-several-machines-10000-devices)). With `--reconnect` the devices behave like real ones when a connection is lost (new ticket, growing pauses, replay, acknowledgements), and the report says how long that took ([Failures under load](benchmarks.md#failures-under-load)). The crate is a library (`run`, `report`, `agent`, `conductor`) with a thin binary, so the end-to-end tests drive agents in process.

### The dashboard

`/dashboard` is a page embedded in the coordinator binary (`crates/api-coordinator/dashboard/`). It draws a Leaflet map. You click to place a circle and choose a radius, or click the corners of one or more polygons, and send an alert. Every delivery report from the workers arrives over Server-Sent Events and lights up the shard's cell: green when it delivered to live sockets, grey when it reached none, with a hover tooltip showing delivered, dropped, outside-the-area counts and the fan-out time. A red ripple expands from the area when an alert you sent is delivered. "Show devices in area" draws the registered devices in the circle or polygon (at most 500 per request).

Design notes:

- The page reads `/dashboard/stream` with `fetch`, because the browser's `EventSource` cannot send the `X-API-Key` header. The key stays in the page's memory only.
- The page itself and its two assets are open (they contain no secrets); the stream and the device list need the operator key, or a sign-in session.
- With `OIDC_ISSUER_URL` set, the page shows **Sign in**. The coordinator sends the browser to the identity provider, checks the ID token when it comes back, maps the person's groups to a role, in the whole deployment or in one organisation, and sets an `HttpOnly` session cookie that the page cannot read. The operator gate accepts that cookie wherever it accepts a key; requests that change something must also send `X-PulseGrid-CSRF: 1`. Sessions live in Redis, so any coordinator replica serves any session ([ADR 0012](adr/0012-dashboard-sign-in-with-openid-connect.md)).
- The page is served with a strict **Content-Security-Policy**: scripts only from the server and the one pinned Leaflet release on cdnjs, connections only to the server, no framing. Everything the server sends is rendered with `textContent`, never as HTML.
- Admins also get a section for **enrolment keys**: it makes them, lists them and revokes them, with or without the devices that used them. A new key is shown once, and is cleared from the page when it is hidden or another operator connects.
- It needs internet access for the Leaflet files and OpenStreetMap tiles.
