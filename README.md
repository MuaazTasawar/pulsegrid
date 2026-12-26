<div align="center">

# 🌐 PulseGrid

**A geo-distributed, real-time alert fanout backend written in Rust.**

Deliver location-targeted alerts to only the devices that need them, over WebSockets, by routing on a geohash grid instead of broadcasting to everyone, and replay what a device missed when it comes back.

![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust)
![Axum](https://img.shields.io/badge/Axum-0.8-blue)
![Tokio](https://img.shields.io/badge/async-tokio-purple)
![Postgres](https://img.shields.io/badge/PostgreSQL-16-336791?logo=postgresql&logoColor=white)
![Redis](https://img.shields.io/badge/Redis-7-DC382D?logo=redis&logoColor=white)
![NATS](https://img.shields.io/badge/NATS%20JetStream-2-27AAE1)
[![CI](https://github.com/MuaazTasawar/pulsegrid/actions/workflows/ci.yml/badge.svg)](https://github.com/MuaazTasawar/pulsegrid/actions/workflows/ci.yml)
[![Security audit](https://github.com/MuaazTasawar/pulsegrid/actions/workflows/audit.yml/badge.svg)](https://github.com/MuaazTasawar/pulsegrid/actions/workflows/audit.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

</div>

---

## Table of Contents

1. [Overview](#overview)
2. [The Problem](#the-problem)
3. [The Solution in One Paragraph](#the-solution-in-one-paragraph)
4. [Architecture at a Glance](#architecture-at-a-glance)
5. [Getting Started](#getting-started)
6. [Documentation](#documentation)
7. [Known Limitations & Honest Caveats](#known-limitations--honest-caveats)
8. [Roadmap](#roadmap)
9. [Tech Stack Summary](#tech-stack-summary)

---

## Overview

PulseGrid is a backend for **location-scoped, real-time alerting**: earthquake early warnings, flash-flood alerts, neighborhood safety networks, anything where a message must reach *the people inside a geographic area, fast*.

It is a portfolio project built to show distributed-systems backend work in Rust: geospatial sharding, real-time fanout, backpressure-aware WebSocket delivery, durable replay for devices that were away, and security for long-lived connections. It is **not** a production emergency system; [Known limitations](#known-limitations--honest-caveats) lists what it does not do, and [Benchmarks](docs/benchmarks.md) explains how far the measurements can be trusted.

It is built as a **Cargo workspace of six members** that compile to **three runnable programs**:

| Program | Crate | Role |
|---|---|---|
| `api-coordinator` | `crates/api-coordinator` | Stateless HTTP API. Registers devices, issues tokens and one-time WebSocket tickets, accepts alerts from operators, resolves them to geohash shards, publishes them durably to NATS JetStream, serves the live dashboard. |
| `fanout-worker` | `crates/fanout-worker` | Stateful WebSocket server. Holds a lease on a set of shards, holds device connections, subscribes to NATS, pushes each alert to the local sockets that are inside the alert circle, replays missed alerts on reconnect. |
| `loadgen` | `crates/loadgen` | Load generator that registers devices, connects them through the ticket flow, fires alerts and measures end-to-end delivery latency, on one machine or several driven together. |

two **libraries** shared by those programs:

| Library | Role |
|---|---|
| `domain` | Pure business logic with no I/O: types, validation, tokens, geohash routing, the wire protocol shared by coordinator and worker. |
| `infra` | Adapters for Postgres, Redis, and NATS / JetStream. |

a **client library** for devices, in JavaScript: [`clients/js`](clients/js/README.md),

and one **test crate**:

| Crate | Role |
|---|---|
| `integration-tests` (`tests/`) | 93 integration and end-to-end tests that start real Postgres, Redis and NATS with `testcontainers`, and, for the end-to-end ones, run the real coordinator and worker in-process. |

---

## The Problem

Detecting a hazard is a solved problem: sensors and threshold rules are well understood. The hard part is the **fanout**: getting a targeted message to potentially hundreds of thousands of nearby devices in seconds, and making sure a device that was briefly offline still learns about it.

The naive approaches fail:

| Naive approach | Why it fails |
|---|---|
| **Broadcast to every connected device** | Cost is O(all users) for every alert, no matter how small the affected area. Wasteful and slow. |
| **Query the DB for "who is nearby" on every alert** | A geospatial scan or join sits on the critical path of a time-critical message. Latency grows with table size. |
| **Fire and forget over plain pub/sub** | A device that is offline, reconnecting, or has a full buffer never sees the alert. |

PulseGrid targets this specific problem, the **routing, fanout and recovery infrastructure**, rather than the sensor or the "panic button".

---

## The Solution in One Paragraph

Every device location is encoded as a **geohash**. The first **4 characters** of that geohash (a cell of about 39 km × 19.5 km) are the device's **shard prefix**. Each fanout worker holds a lease on a set of shard prefixes and holds the WebSocket connections for devices in them. When an operator sends an alert with a center and radius, the coordinator computes **which shard cells the circle overlaps** (BFS over geohash neighbors, pruned by haversine distance) and publishes **one durable NATS JetStream message per overlapping shard** on `alerts.geo.<prefix>`. Only workers owning those shards receive it. Each worker pushes it to the local sockets whose position is **inside the circle** and reports what it delivered. Devices acknowledge alerts; when a device reconnects, the worker replays what it missed from JetStream. Work scales with **the size of the affected area**, not with the total user base.

---

## Architecture at a Glance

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
        API["api-coordinator<br/>Axum HTTP :8090<br/>- registration, tokens, WS tickets<br/>- location updates, revocation<br/>- alert dispatch<br/>- dashboard + SSE stream<br/>- retention sweep<br/>- per-IP rate limiting"]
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

    D1 -- "register, ws-ticket" --> API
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

The **control plane** (the coordinator) is stateless and can be scaled freely; the **delivery plane** (the workers) holds the sockets, one worker per shard. The full picture, with every request flow as a sequence diagram, is in [Architecture](docs/architecture.md); how a circle becomes shards is in [Routing](docs/routing.md); why it is built this way is in the [decision records](docs/adr/README.md).

---

## Getting Started

### Prerequisites

- **Rust**, version pinned by `rust-toolchain.toml` (currently 1.97). `rustup` installs it automatically the first time you build.
- **Docker** with Compose v2 (infrastructure, the integration tests, and the optional container build).
- **PowerShell** for the helper scripts in `scripts/` (Windows PowerShell 5.1 or PowerShell 7). Everything they do can be done with `curl`; see [Smoke test](#smoke-test).
- **Node 22** or later, only for the tests of the JavaScript client.
- Optional: [`websocat`](https://github.com/vi/websocat) for opening a WebSocket by hand.

### Run locally

<details open>
<summary><b>Windows (PowerShell)</b></summary>

```powershell
git clone https://github.com/MuaazTasawar/pulsegrid.git
cd pulsegrid

docker compose up -d postgres redis nats      # infrastructure (NATS runs with JetStream)
.\scripts\gen-secrets.ps1                     # creates or updates .env with real secrets

cargo run -p api-coordinator                  # terminal 1: runs migrations on boot, port 8090
cargo run -p fanout-worker                    # terminal 2: leases the shards, port 8081
```

Scripts you download may need `Unblock-File .\scripts\<name>.ps1` before PowerShell will run them.
</details>

<details>
<summary><b>Linux / macOS (bash)</b></summary>

```bash
git clone https://github.com/MuaazTasawar/pulsegrid.git
cd pulsegrid
cp .env.example .env
# Edit .env: set JWT_SECRET and OPERATOR_API_KEYS, e.g. with  openssl rand -hex 32

docker compose up -d postgres redis nats
docker compose exec postgres sh -c 'until pg_isready -U pulsegrid; do sleep 1; done'

cargo run -p api-coordinator   # terminal 1
cargo run -p fanout-worker     # terminal 2
```
</details>

The start order does not matter any more: a device learns where to connect from its ticket ([Smoke test](#smoke-test)), not from registration. If the worker says a shard is already leased by another process, stop that process or wait `SHARD_LEASE_TTL_SECS` (see [Troubleshooting](docs/troubleshooting.md#troubleshooting)).

### Smoke test

**With the scripts** (PowerShell, with the coordinator and a worker running):

```powershell
.\scripts\smoke.ps1          # register -> ticket -> socket -> alert -> delivery
.\scripts\replay-smoke.ps1   # acknowledge A, go offline, alert B is sent, reconnect: only B is replayed
```

**By hand**, the full path:

**1. Register a device** (Karachi) and note `device_id`, `token` and `shard_prefix`. Registration is open in development; in production the device also sends an enrolment key that an admin made, as `-H "X-Enrolment-Key: pgek_..."` ([enrolment keys](docs/api.md#enrolment-keys)).

```bash
curl -s -X POST http://localhost:8090/devices/register \
  -H "Content-Type: application/json" \
  -d '{"lat":24.8607,"lon":67.0011}'
# {"device_id":"c8b0...","token":"eyJ0...","shard_prefix":"tkrt", ...}
```

**2. Ask for a one-time ticket** (valid 30 s, usable once):

```bash
curl -s -X POST http://localhost:8090/devices/ws-ticket \
  -H "Authorization: Bearer <token>"
# {"ws_url":"ws://localhost:8081","ticket":"...","shard_prefix":"tkrt"}
```

**3. Open the WebSocket** on the `ws_url` you were given:

```bash
websocat "ws://localhost:8081/connect/<device_id>?ticket=<ticket>"
# first message you see: {"type":"replay_complete","replayed":0}
```

**4. Fire an alert** from another terminal (use a key from `OPERATOR_API_KEYS` in `.env`):

```bash
curl -s -X POST http://localhost:8090/alerts \
  -H "Content-Type: application/json" \
  -H "X-API-Key: <operator key>" \
  -d '{"lat":24.8607,"lon":67.0011,"radius_meters":5000,"severity":"critical","title":"Earthquake Warning","message":"Magnitude 5.2 detected nearby"}'
```

The JSON alert arrives on the WebSocket within a few tens of milliseconds, and the worker logs a line like:

```
INFO fanout_worker::subscriber: alert fanned out to shard shard=tkrt alert_id=... delivered=1 dropped=0 filtered_out=0 broadcast_duration_us=46
```

**5. Change it or call it off** with the `alert_id` from the answer:

```bash
curl -s -X PATCH http://localhost:8090/alerts/<alert_id> \
  -H "Content-Type: application/json" -H "X-API-Key: <operator key>" \
  -d '{"severity":"warning","expires_in_seconds":600}'
curl -s -X POST http://localhost:8090/alerts/<alert_id>/cancel \
  -H "Content-Type: application/json" -H "X-API-Key: <operator key>" -d '{"reason":"false alarm"}'
```

The socket receives the alert again with `"revision":2`, then `{"type":"alert_cancelled",...}`. [What a device must do with them](docs/api.md#get-connectdevice_idticketticket-websocket-worker).

**6. Check presence** while the socket is open (operator key required):

```bash
curl -i -H "X-API-Key: <operator key>" http://localhost:8081/admin/presence/<device_id>
```

### The live dashboard

Open `http://localhost:8090/dashboard`, paste an operator key and press **Connect**, or, when [sign-in](docs/security.md) is set up, press **Sign in** and use your organisation's account. The status line should read "connected, waiting for deliveries". Click the map and set a radius, or choose **polygon** as the area and click its corners (**Add another shape** starts a second one for the same alert), then press **Send alert**: each shard cell reports back. To see green cells, keep some devices connected, for example with `cargo run --release -p loadgen -- --devices 50 --alerts 100 --interval-ms 1000` (start the coordinator with `RATE_LIMIT_DISABLED=true` first, or it throttles the load generator, which holds its devices only while it runs). To give the text in more languages, press **Add a translation**. To send it later, choose **at a set time** under **Send** and pick the time. Recent alerts are listed with their status, and an active or scheduled one can be cancelled there. "Show devices in area" draws the registered devices inside the circle or polygon.

### Run everything in Docker

`docker-compose.yml` also defines `api-coordinator` and `fanout-worker` services built from the `Dockerfile`. Their `env_file` is `.env.docker`, the container-side configuration, which uses service names and container ports. The host-run `.env` uses `localhost` and host ports, which would be wrong **inside** containers. Create it once:

```powershell
.\scripts\gen-secrets.ps1 -Docker            # or:  copy .env.docker.example .env.docker
docker compose up -d --build
```

`gen-secrets -Docker` generates its own random secrets, different from the ones in `.env`, so do not mix a host-run coordinator with containerised workers. `docker-compose.scale.yml` reads the same `.env.docker` for all of its services (and repeats the three URLs); it is what `bench.ps1` uses.

### Next steps

- **Run the tests:** `cargo test --workspace --exclude integration-tests` (no Docker), then `cargo test -p integration-tests` (needs Docker). See [Testing](docs/testing.md).
- **Load-test it:** `.\scripts\bench.ps1 -Devices 500 -Alerts 30` runs the two-worker benchmark. See [Benchmarks](docs/benchmarks.md).
- **Deploy it on one server with TLS:** [`deploy/PRODUCTION.md`](deploy/PRODUCTION.md).
- **Deploy it on Kubernetes:** the Helm chart in [`deploy/helm/pulsegrid`](deploy/helm/pulsegrid); see [Kubernetes](docs/kubernetes.md).
- **Something does not work:** [Troubleshooting](docs/troubleshooting.md).

---

## Documentation

| Page | What it covers |
|---|---|
| [Architecture](docs/architecture.md) | Components, end-to-end flows as sequence diagrams, repository layout, what each crate does |
| [Routing](docs/routing.md) | How an alert circle becomes geohash shards, and what that guarantees |
| [Data model and keys](docs/data-model.md) | Postgres tables, Redis keys, NATS subjects and the JetStream stream |
| [API reference](docs/api.md) | Every HTTP and WebSocket endpoint |
| [Configuration](docs/configuration.md) | Every environment variable |
| [Security](docs/security.md) | Device and operator authentication, and what is not covered |
| [Operations](docs/operations.md) | Failure behavior, logs, metrics, health, several workers |
| [Testing](docs/testing.md) | Unit, integration, end-to-end, property and fuzz tests |
| [Benchmarks](docs/benchmarks.md) | Load generator, 10,000 devices on separate hosts, two-worker benchmark, results and their limits |
| [CI and containers](docs/ci-and-containers.md) | CI jobs, image scan, dependency audit, Dockerfile, Compose |
| [Troubleshooting](docs/troubleshooting.md) | Symptoms, causes and fixes |
| [Decision records](docs/adr/README.md) | Why the main design choices were made, and what they cost |
| [Production deployment](deploy/PRODUCTION.md) | One server with TLS, Prometheus, Alertmanager and backups |
| [Kubernetes](docs/kubernetes.md) | Helm chart, worker groups, ingress, `helm test`, CI in kind |
| [Contributing](CONTRIBUTING.md) | Setting up, required checks, conventions |
| [Security policy](SECURITY.md) | How to report a vulnerability, and what is in scope |
| [Changelog](CHANGELOG.md) | What changed, milestone by milestone |

---

## Known Limitations & Honest Caveats

These are listed so no one mistakes the system for something it isn't.

**Measurement and testing**

1. **The benchmarks do not show a maximum.** The largest runs had [10,000 devices on seven small cloud machines](docs/benchmarks.md#10000-devices-on-separate-hosts), at two rates, inside one data centre and without TLS; larger runs have not been made. The older single-machine runs vary a lot in the tail ([Run-to-run variance](docs/benchmarks.md#run-to-run-variance)). Quote no number from this repository as a capacity claim.
2. **No automated tests for TLS, real devices or multiple hosts.** Postgres, Redis and NATS outages are tested for a few seconds each ([Reliability & Failure Behavior](docs/operations.md#reliability--failure-behavior)); the nightly [failure runs](docs/benchmarks.md#failures-under-load) kill a worker, Redis and NATS under load. Long outages are not tested.
3. **The CI workflow, including the Docker build, only proves what it runs.** It is configured in `.github/workflows/ci.yml`; check the Actions tab for the current result.

**Behavior and design**

4. **A targeted shard is all or nothing** ([What this does and does not guarantee](docs/routing.md#what-this-does-and-does-not-guarantee)). Routing is exact at the level of cells, but a shard the circle only clips still receives the alert, and its worker filters every socket.
5. **Live delivery is best effort.** A full per-device queue drops that alert for that device; recovery needs a reconnect and a replay inside the retention window (`ALERT_STREAM_MAX_AGE_SECS`, default one hour) and the replay limit (`REPLAY_MAX_ALERTS`, default 50, newest kept).
6. **A cancellation can miss a device that moved away.** It goes to the shards the alert went to, so a device that has since moved to another shard, or is away for longer than the stream keeps messages, does not hear of it ([ADR 0014](docs/adr/0014-alert-lifecycle-in-the-alert-stream.md)). Give alerts an expiry.
7. **No exactly-once guarantee** ([Reliability & Failure Behavior](docs/operations.md#reliability--failure-behavior)).
8. **`total_devices_notified` in the dispatch response is a Postgres count** of registered devices, not a count of live deliveries ([POST /alerts](docs/api.md#post-alerts)). Use the telemetry or `GET /alerts/{id}` for live numbers.
9. **After a worker crash, tickets name the dead worker until its lease expires** (default 30 s).
10. **Operator identity is a name tied to a static key** ([What is not covered](docs/security.md#what-is-not-covered)): changes are audited per operator, and keys have a role and an optional expiry. For people, the dashboard has sign-in through an OpenID Connect provider; scripts still use keys.
11. **TLS comes only from the production overlay** (Caddy, [`deploy/PRODUCTION.md`](deploy/PRODUCTION.md)) or your Kubernetes ingress, and Postgres, Redis and NATS are single instances in the base and production Compose files. The services can use a NATS cluster, Redis Sentinel and a Postgres failover endpoint ([Operations](docs/operations.md)), and `docker-compose.ha.yml` shows the first two; the Helm chart expects all three to be run separately.
12. **An enrolment key is shared by a batch of devices.** In production a device needs one to register; whoever has a copy can register devices until it is revoked, expires or runs out of places ([ADR 0015](docs/adr/0015-enrolment-keys-for-device-registration.md)). Admins manage them in the dashboard or through the API. Outside production registration is open (rate limited only) unless `DEVICE_ENROLMENT=key` is set.
13. **The dashboard shows real device positions** to anyone with an operator key (capped at 500 per request) and needs internet access for Leaflet and map tiles.

**Operations**

14. **The compose app services read `.env.docker`, not `.env`.** Create it with `.\scripts\gen-secrets.ps1 -Docker` ([Run everything in Docker](#run-everything-in-docker)). Its secrets differ from `.env`, so a host-run process and a container do not accept each other's tokens.
15. **Registering many devices at once is slow on a dev machine** (database pool contention, [What this does not show](docs/benchmarks.md#what-this-does-not-show)).
16. **The Docker build is a full release compile** and takes many minutes without a warm BuildKit cache.
17. **The Rust version is pinned** (`rust-toolchain.toml`, CI, Dockerfile). Upgrading is a deliberate change: bump all three, fix whatever the new lints report, commit.

---

## Roadmap

**Done**
- [x] Per-device distance filter in the worker for circle-accurate delivery
- [x] Durable delivery with NATS JetStream: acknowledgements, cursors, replay on reconnect
- [x] Connection ids so a newer connection is never removed by an older one's cleanup
- [x] Shard leases with renewal and release on shutdown
- [x] Operator authentication for `POST /alerts`, `/admin/*` and the dashboard
- [x] One-time WebSocket tickets; shard and position taken from the server, never the client
- [x] Device revocation and deregistration endpoints
- [x] Optional asymmetric (Ed25519) token signing
- [x] Readiness probes; data retention
- [x] Redis and NATS testcontainers; automated end-to-end tests in CI
- [x] Multi-worker benchmark harness (on one host)
- [x] Repeated benchmark runs with a summary of the spread (median, min, max, std dev)
- [x] Outage tests for Postgres, Redis and NATS; revocations that survive Redis losing its data
- [x] Named operator keys, key rotation without a gap, and an audit trail of who dispatched, revoked or deleted what
- [x] Property tests for routing, geometry, wire formats, keys, tokens and replay; fuzzing of every parser of outside input, in CI
- [x] Live map dashboard with per-shard delivery reports
- [x] Exact shard routing (distance from the center to the nearest point of each cell)
- [x] TLS termination for a single-server deployment (Caddy with automatic certificates), with Prometheus, Alertmanager and backups
- [x] Per-route, per-shard and end-to-end delivery metrics, process metrics, a Grafana dashboard, and alert rules that are all tested and checked against the code
- [x] Operator roles (viewer, dispatcher, admin) and key expiry, with refusals audited and an alert before an operator is locked out
- [x] Helm chart with worker groups, ingress, ServiceMonitor and `helm test`, installed and tested end to end in kind on every push
- [x] Worker pools: shards shared out automatically (rendezvous hashing) and handed over when a worker joins or leaves; scaled by KEDA on connection count
- [x] Load tests across several machines with merged HDR histograms and no shared clock, and a runbook for 10,000+ devices
- [x] Single sign-on for the dashboard (OpenID Connect), with roles from the person's groups
- [x] Failover of Postgres, Redis (Sentinel) and NATS (cluster) without restarting the services
- [x] Nightly load run in CI: three load agents against the chart in a three-node kind cluster
- [x] Alert lifecycle: cancel, update and expire an alert, with the devices told live or on reconnect
- [x] Controlled device registration with enrolment keys that expire, run out and can be revoked with their devices
- [x] Failures under load: a worker, Redis and NATS killed every night with thousands of devices connected, and the recovery measured
- [x] Polygon alert areas, drawn on the dashboard and delivered to exactly the shape drawn
- [x] Several organisations on one deployment, each with its own operators, devices and alerts
- [x] A JavaScript client library for devices, which can also renew their token and notice a dead connection
- [x] Areas of several shapes in one alert, also across longitude 180
- [x] Alerts in several languages, each device getting the text in its own
- [x] Scheduled alerts, sent once at their time by whichever coordinator is up, and changed or called off until then
- [x] Published benchmark results at 10,000 devices on separate hosts

---

## Tech Stack Summary

| Layer | Choice | Why |
|---|---|---|
| Language | **Rust** (pinned by `rust-toolchain.toml`) | Memory safety, no GC pauses, strong concurrency story |
| Async runtime | **tokio** | De facto standard; the rest of the stack builds on it |
| Web / WebSocket / SSE | **Axum 0.8** | HTTP, WebSocket and Server-Sent Events in one framework, tower middleware ecosystem |
| Database | **PostgreSQL 16 via sqlx 0.9** | Durable device registry, delivery records and operator audit trail; embedded migrations; SQL circle queries |
| Cache / coordination | **Redis 7 via deadpool-redis** | Shard leases, one-time tickets, device locations, revocations, presence, replay cursors |
| Messaging | **NATS 2 with JetStream (async-nats)** | Low-latency live fanout plus a durable, replayable alert stream; subject hierarchy maps onto geohash prefixes |
| Geospatial | **`geohash` crate + custom BFS/haversine** | The routing logic itself is the novel part |
| Concurrency primitives | **concurrent maps, bounded `tokio::sync::mpsc`, broadcast channels** | Sharded connection registry; per-connection backpressure; in-process fan-out of telemetry |
| Auth | **jsonwebtoken** (HS256, optional Ed25519), one-time tickets, operator API keys | Stateless device tokens; tickets keep tokens out of URLs |
| Validation | **validator** | Declarative request validation |
| Rate limiting | **tower_governor** | Per-IP token buckets |
| TLS provider | **rustls (ring)** | Installed explicitly at startup |
| Observability | **tracing + tracing-subscriber**, hand-rolled Prometheus text, Prometheus + Alertmanager + Grafana | Structured logs with request ids; metrics by route and shard; tested alert rules; a provisioned dashboard |
| Dashboard | **Leaflet** (pinned, from cdnjs), Server-Sent Events | Live per-shard view, embedded in the coordinator binary |
| Load testing | **tokio-tungstenite + hdrhistogram + reqwest + clap** | Models sustained authenticated WS connections, which generic HTTP load tools don't |
| Tests | **testcontainers** (Postgres, Redis, NATS) | Isolated, reproducible infrastructure per test; real services in-process for end-to-end |
| CI / containers | **GitHub Actions, Docker (BuildKit)** | Lint, tests and image build on every push |

---

<div align="center">

**PulseGrid** was built to demonstrate distributed-systems backend engineering in Rust: geospatial sharding, real-time fanout, backpressure-aware WebSocket delivery, durable replay, and secured long-lived connections, with its limitations documented openly.

Repository: [`github.com/MuaazTasawar/pulsegrid`](https://github.com/MuaazTasawar/pulsegrid) · Licensed under the [MIT License](LICENSE)

</div>
