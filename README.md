<div align="center">

# 🌐 PulseGrid

**Real-time alerts for the people inside an area, and nobody else.**

[![CI](https://github.com/MuaazTasawar/pulsegrid/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/MuaazTasawar/pulsegrid/actions/workflows/ci.yml)
[![Security audit](https://github.com/MuaazTasawar/pulsegrid/actions/workflows/audit.yml/badge.svg)](https://github.com/MuaazTasawar/pulsegrid/actions/workflows/audit.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
![Rust](https://img.shields.io/badge/Rust-1.97-orange?logo=rust)
![Axum](https://img.shields.io/badge/Axum-0.8-blue)
![PostgreSQL](https://img.shields.io/badge/PostgreSQL-16-336791?logo=postgresql&logoColor=white)
![Redis](https://img.shields.io/badge/Redis-7-DC382D?logo=redis&logoColor=white)
![NATS](https://img.shields.io/badge/NATS%20JetStream-2-27AAE1)
![Kubernetes](https://img.shields.io/badge/Kubernetes-Helm-326CE5?logo=kubernetes&logoColor=white)

Draw an area on a map, write the alert, press send. Every connected device inside gets it in milliseconds,
and a device that was offline gets it when it comes back.

[Getting started](#getting-started) · [Screenshots](#screenshots) · [How it works](#how-it-works) · [Benchmarks](#benchmarks) · [API](#api) · [Production](#running-in-production) · [Documentation](#documentation)

<a href="https://cdn.jsdelivr.net/gh/MuaazTasawar/pulsegrid@aa4cf3424caeb764f377efd88a9552a1852ba0e6/docs/media/pulsegrid-demo.mp4"><img src="docs/media/pulsegrid-demo.gif" alt="An operator picks an area on the dashboard map and sends a flood warning. Two of three devices show it at once, one of them in Urdu. The third is offline and gets it when it reconnects." width="900"></a>

<sub>Click the picture for the full video (70 seconds, no sound).</sub>

</div>

---

## Table of Contents

1. [Overview](#overview)
2. [Highlights](#highlights)
3. [Screenshots](#screenshots)
4. [Getting Started](#getting-started)
5. [How it works](#how-it-works)
6. [Benchmarks](#benchmarks)
7. [Connecting a device](#connecting-a-device)
8. [API](#api)
9. [Configuration](#configuration)
10. [Security](#security)
11. [Running in production](#running-in-production)
12. [Testing and quality](#testing-and-quality)
13. [Documentation](#documentation)
14. [Known Limitations & Honest Caveats](#known-limitations--honest-caveats)
15. [Tech stack](#tech-stack)
16. [Project history](#project-history)
17. [License](#license)

---

## Overview

PulseGrid is a backend for **location-based, real-time alerts**: flood and earthquake warnings, gas leaks, power cuts, anything where a message must reach the people in one area, fast. It handles the routing, the delivery and the recovery. It does not detect hazards.

Getting a message to everyone nearby sounds simple, but the obvious ways break down:

| Obvious way | Why it fails |
|---|---|
| Send it to every connected device | Each alert costs as much as the whole user base, however small the area is |
| Ask the database who is nearby, for each alert | A search over all devices sits in the path of an urgent message |
| Send it once and forget it | A device that is offline or reconnecting never hears of it |

PulseGrid splits the map into cells and sends an alert only to the servers that hold the devices of those cells. It keeps the alert for an hour by default, so devices that were away can catch up.

| Part | What it does | Folder |
|---|---|---|
| `api-coordinator` | HTTP API and dashboard: registers devices, accepts alerts and decides which cells get them | [`crates/api-coordinator`](crates/api-coordinator) |
| `fanout-worker` | Holds the devices' WebSocket connections, delivers alerts and replays missed ones | [`crates/fanout-worker`](crates/fanout-worker) |
| `loadgen` | Load generator that measures delivery times, on one machine or several together | [`crates/loadgen`](crates/loadgen) |
| `domain`, `infra` | Shared libraries: the rules without any I/O, and the Postgres, Redis and NATS adapters | [`crates/domain`](crates/domain), [`crates/infra`](crates/infra) |
| Device client | JavaScript library for devices, without dependencies | [`clients/js`](clients/js/README.md) |

> **Status:** a portfolio project, built and tested like a production service, but never used in a real emergency. Read the [known limitations](#known-limitations--honest-caveats) before you rely on it.

---

## Highlights

**Delivery**

- **Only the area you draw.** A circle, a polygon, or several shapes in one alert, also across longitude 180. The worker checks each device's position against the exact shape.
- **Missed alerts are caught up.** Devices confirm what they received. After a reconnect they get what they missed, and nothing they already confirmed.
- **Alerts can change.** Update, cancel or expire one, or schedule it for later. Devices are told live or when they reconnect.
- **Every device in its own language.** One alert carries several texts, and each device gets the one it asked for.

**Operation**

- **Grows by adding workers.** Workers share the cells among themselves and hand them over when one joins or leaves.
- **Failures are tested, not assumed.** A nightly run kills a worker, Redis and NATS with thousands of devices connected and measures the recovery.
- **Watchable.** Prometheus metrics, a Grafana dashboard, tested alert rules, and logs with request ids.

**Control**

- **Roles and an audit trail.** Viewer, dispatcher and admin, with API keys or single sign-on (OpenID Connect).
- **Several organisations on one deployment.** Each sees and reaches only its own devices.
- **Controlled registration.** Devices join with enrolment keys that expire, run out and can be revoked together with their devices.

---

## Screenshots

These show the real dashboard and services, running on one PC with 143 made-up devices in Karachi. In the video, the three device cards belong to a small demo page, but the devices behind them are real clients that use the [JavaScript library](clients/js/README.md).

**An alert, just delivered.** The green cell reports 47 deliveries, one for each device inside the circle; the 79 other devices in the same cell were left out.

<img src="docs/media/dashboard-alert.jpg" alt="Dashboard map of Karachi with a circle around the city centre, blue dots for devices and a green cell that reports 47 deliveries. The side panel lists recent alerts with buttons to cancel them." width="900">

**One alert for two areas.** Click the corners of each shape on the map, then see which devices are inside before you send.

<img src="docs/media/dashboard-polygons.jpg" alt="Two four-sided areas drawn on the map with the devices inside them, next to the form for severity, title, message, language, expiry and send time." width="900">

<details>
<summary><b>Enrolment keys: decide which devices may join</b></summary>

<br>

An admin makes one key for each batch of devices, with a limit and an expiry date. The key itself is shown only once.

<img src="docs/media/dashboard-keys.png" alt="The form for a new enrolment key above a list of three keys, each with its device limit, its expiry date and a button to revoke it." width="420">

</details>

<sub>Map data © <a href="https://www.openstreetmap.org/copyright">OpenStreetMap contributors</a>.</sub>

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

The start order does not matter: a device learns where to connect from its ticket ([Smoke test](#smoke-test)), not from registration. If the worker says a shard is already leased by another process, stop that process or wait `SHARD_LEASE_TTL_SECS` (see [Troubleshooting](docs/troubleshooting.md#troubleshooting)).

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

Open `http://localhost:8090/dashboard`, paste an operator key from `.env` and press **Connect**. With [single sign-on](docs/security.md) set up, press **Sign in** instead. The status line should read "connected, waiting for deliveries".

1. Click the map and set a radius, or choose **polygon** and click the corners.
2. Press **Show devices in area** to see who is inside.
3. Write the text, choose the severity and when it expires, and press **Send alert**.
4. Cells that delivered the alert turn green. Under **Recent alerts** you can cancel it.

You need connected devices to see green cells. The load generator can provide some; start the coordinator with `RATE_LIMIT_DISABLED=true` first, or it slows them down:

```powershell
cargo run --release -p loadgen -- --devices 50 --alerts 100 --interval-ms 1000
```

### Run everything in Docker

`docker-compose.yml` also defines `api-coordinator` and `fanout-worker` services built from the `Dockerfile`. Their `env_file` is `.env.docker`, the container-side configuration, which uses service names and container ports. The host-run `.env` uses `localhost` and host ports, which would be wrong **inside** containers. Create it once:

```powershell
.\scripts\gen-secrets.ps1 -Docker            # or:  copy .env.docker.example .env.docker
docker compose up -d --build
```

`gen-secrets -Docker` generates its own random secrets, different from the ones in `.env`, so do not mix a host-run coordinator with containerised workers. `docker-compose.scale.yml` reads the same `.env.docker` for all of its services (and repeats the three URLs); it is what `bench.ps1` uses.

---

## How it works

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

1. **A device registers** with its position, which is turned into a [geohash](https://en.wikipedia.org/wiki/Geohash). The first four characters name its cell (its *shard*), about 39 km × 19.5 km in size.
2. **It trades its token for a one-time ticket** and opens a WebSocket to the worker that holds its cell.
3. **An operator sends an alert.** The coordinator works out which cells the area touches and publishes one durable message for each of them on NATS JetStream.
4. **Only the workers that hold those cells get it.** Each one sends it to its connected devices inside the exact area and reports the result to the dashboard.
5. **The device confirms.** When it reconnects after a break, the worker replays the alerts it has not confirmed.

So the work grows with the size of the area, not with the number of users. The [architecture page](docs/architecture.md) shows every flow as a sequence diagram, [Routing](docs/routing.md) explains how an area becomes cells, and the [decision records](docs/adr/README.md) say why it is built this way and what that costs.

---

## Benchmarks

Measured in December 2026 with **10,000 connected devices** on seven small cloud machines (2 vCPUs each), with every alert going to all of them. Each figure is the median of three runs:

| | One worker | Two workers |
|---|---|---|
| Messages delivered per run | 1,200,000 of 1,200,000 | 1,200,000 of 1,200,000 |
| Delivered twice | 0 | 0 |
| Deliveries per second | 41,238 | 41,284 |
| Half of the deliveries took less than | 64.0 ms | **37.8 ms** |
| 99% took less than | 128.0 ms | **77.8 ms** |

The time runs from the operator's request until the device has the alert. The rate is what the test sent, **not the maximum**. The machines were in one data centre and used no TLS, so real devices add the delay of their own connection. [Benchmarks](docs/benchmarks.md#10000-devices-on-separate-hosts) has the full tables, the method, a runbook to repeat it, and how far to trust the numbers.

---

## Connecting a device

The [JavaScript client](clients/js/README.md) registers the device, keeps it connected, follows it when it moves, and hands your app each alert:

```js
import { PulseGridDevice } from 'pulsegrid-client';

const device = new PulseGridDevice({
  url: 'https://alerts.example.org',
  enrolmentKey: process.env.ENROLMENT_KEY, // if the server asks for one
  language: 'ur',                          // optional
  async onAlert(alert) { await show(alert); },
  async onCancelled(alert) { await hide(alert.id); },
});

await device.start({ lat: 24.8607, lon: 67.0011 });
```

It is not published to npm; copy the folder or install it from a checkout. It is tested with Node, not yet in a browser or in React Native. Devices in other languages can follow the [WebSocket protocol](docs/api.md#get-connectdevice_idticketticket-websocket-worker).

---

## API

| Who | Endpoint | Purpose |
|---|---|---|
| Device | `POST /devices/register` | Join, and get an id and a token |
| Device | `POST /devices/ws-ticket` | Get a one-time ticket for the WebSocket |
| Device | `GET /connect/{device_id}?ticket=` | Receive alerts (WebSocket, on the worker) |
| Device | `PUT /devices/location` | Report a new position |
| Operator | `POST /alerts` | Send an alert now, or schedule it with `send_at` |
| Operator | `PATCH /alerts/{id}`, `POST /alerts/{id}/cancel` | Change it or call it off |
| Operator | `GET /alerts`, `GET /alerts/{id}` | See alerts and what was delivered |
| Admin | `/admin/enrolment-keys`, `/admin/devices/{id}/revoke`, `GET /admin/audit` | Control who joins, and see who did what |

The [API reference](docs/api.md) covers every endpoint with its fields, errors and rate limits.

---

## Configuration

Everything is set with environment variables. `scripts/gen-secrets.ps1` writes a working `.env` for you. These are the ones to know:

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL`, `REDIS_URL`, `NATS_URL` | none | Where the three services are. The worker does not use Postgres |
| `JWT_SECRET` | none | Signs device tokens. An Ed25519 key pair can be used instead |
| `OPERATOR_API_KEYS` | empty | Operators as `name[;role=...][;org=...][;expires=...]:key`, separated by commas |
| `PULSEGRID_ENV` | `dev` | With `production` the services refuse to start with weak secrets |
| `DEVICE_ENROLMENT` | `open`, in production `key` | Whether a device needs an enrolment key to register |
| `WORKER_PUBLIC_URL` | `ws://localhost:<port>` | The address devices use to reach the worker |
| `ALERT_STREAM_MAX_AGE_SECS` | `3600` | How far back a device can catch up |

The [configuration page](docs/configuration.md) lists all of them.

---

## Security

- **Tokens never appear in URLs.** A device trades its token for a ticket that works once, for 30 seconds.
- **The server decides where a device is connected.** The worker takes the position from the server's record, not from the connection request.
- **Operators have names, roles and expiry dates.** Every alert, change and revocation is recorded with the name of whoever made it.
- **Single sign-on for the dashboard** through any OpenID Connect provider, with roles taken from the person's groups.
- **Revoking works at once.** A revoked device is disconnected, and its token stops working.
- **Dependencies are watched.** CI scans the container image, and a separate workflow checks for known vulnerabilities.

[Security](docs/security.md) describes each control and lists what is not covered. Please report vulnerabilities as described in the [security policy](SECURITY.md).

---

## Running in production

| Way | What you get | Guide |
|---|---|---|
| **One server** | Docker Compose with automatic HTTPS (Caddy), Prometheus, Alertmanager, Grafana, database backups, and a deploy script that rolls back when the health check fails | [`deploy/PRODUCTION.md`](deploy/PRODUCTION.md) |
| **Kubernetes** | Helm chart with worker pools, ingress, KEDA autoscaling on connections, ServiceMonitor and `helm test` | [Kubernetes](docs/kubernetes.md) |

CI publishes the container image only after lint, unit and integration tests have passed. The services can use a Postgres failover endpoint, Redis Sentinel and a NATS cluster, and follow a failover without a restart; see [Operations](docs/operations.md#highly-available-dependencies).

---

## Testing and quality

```powershell
cargo test --workspace --exclude integration-tests   # unit and property tests, no Docker
```

```powershell
cargo test -p integration-tests                      # needs Docker
```

- **Unit and property tests** for routing, geometry, tokens, wire formats and replay.
- **93 integration and end-to-end tests** against real Postgres, Redis and NATS, most of them with the real coordinator and worker.
- **Fuzzing** of the parsers that read outside input, on every push.
- **The Helm chart is installed and tested** in a real Kubernetes cluster (kind) on every push.
- **Nightly load and failure runs** with thousands of devices.

[Testing](docs/testing.md) says what each layer covers, and what none of them does. To contribute, start with [CONTRIBUTING.md](CONTRIBUTING.md).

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

## Tech stack

<details>
<summary><b>What is used, and why</b></summary>

<br>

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

</details>

---

## Project history

PulseGrid was built in phases, and the [changelog](CHANGELOG.md) describes them all. The larger steps were durable delivery with replay, single sign-on, polygon areas, scheduled alerts, several languages, the device client, several organisations, and the 10,000-device benchmark.

**Not done yet**

- A trial with real devices in everyday use
- Push notifications, to reach phones whose app is in the background
- Faster registration when thousands of devices join at once
- A load test that finds the maximum

---

## License

[MIT](LICENSE)
