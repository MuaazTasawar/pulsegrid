# Benchmarks

[← Back to the README](../README.md) · [All docs](README.md)

How to load-test PulseGrid, what was measured, and how far the numbers can be trusted.

> **Read this with the caveats.** All numbers below come from **one Windows machine** where the load generator, Docker, the databases and the desktop shared the same CPUs. They show that the system works at this load. They are not a capacity figure, and the [result](#result) is a single run; [run-to-run variance](#run-to-run-variance) shows how much single runs vary.

- [Run the load generator](#run-the-load-generator)
- [Run the two-worker benchmark](#run-the-two-worker-benchmark)
- [Methodology](#methodology)
- [The harness](#the-harness)
- [Result](#result)
- [Run-to-run variance](#run-to-run-variance)
- [What this does not show](#what-this-does-not-show)

## Run the load generator

```powershell
cargo run --release -p loadgen -- --devices 500 --alerts 30
```

Start the coordinator with `RATE_LIMIT_DISABLED=true`, otherwise registration is throttled. Use `--release`; debug builds distort latency numbers.

| Flag | Default | Meaning |
|---|---|---|
| `--coordinator` | `http://localhost:8090` | Where to register, get tickets and dispatch |
| `--operator-key` | `OPERATOR_API_KEYS` from the environment or `./.env` | Key for `POST /alerts` |
| `--devices` | `200` | Devices to register and keep connected |
| `--alerts` | `20` | Measured alerts to send |
| `--warmup-alerts` | `2` | Alerts sent first and excluded from the statistics |
| `--interval-ms` | `500` | Pause between alerts |
| `--lat` / `--lon` | `24.8607` / `67.0011` | Center of the device scatter and of every alert |
| `--spread-meters` | `3000` | Devices are placed uniformly within this radius |
| `--radius-meters` | `5000` | Alert radius (the spread must stay under 90% of it so every device is inside) |
| `--setup-concurrency` | `64` | Devices set up at the same time |
| `--drain-secs` | `5` | Keep listening this long after the last alert |
| `--replay-wait-secs` | `60` | Longest wait for the connect-time replay to finish on every device |
| `--keep-devices` | off | Do not delete the devices afterwards |
| `--json` | off | Print one JSON object instead of the text report |

## Run the two-worker benchmark

```powershell
.\scripts\bench.ps1 -Devices 500 -Alerts 30
```

It starts `docker-compose.scale.yml` (the coordinator and two workers, each limited to one CPU, on disjoint shards), waits until all three are ready, runs `loadgen` in release mode, prints the result and saves it under `bench-results\` together with the settings, the commit and your CPU and memory. Stop natively running coordinator and worker processes first; ports and shard leases would clash. The default center sits on the border of two shards, so about half the devices connect to each worker. Results and their caveats are [below](#result).

One run cannot tell a stable result from a lucky one. To measure the spread, run the same benchmark several times:

```powershell
.\scripts\bench-repeat.ps1 -Runs 5 -Devices 500 -Alerts 30
```

It saves every run under `bench-results\series-<timestamp>\`, restarts the coordinator and workers between runs (`-NoRestart` keeps them warm), and ends with a summary of each measure across the runs: median, minimum, maximum and standard deviation. The summary is also written to `summary.json` and to `summary.md`, a table that can be pasted into this page. Any saved results can be summarised later:

```powershell
.\scripts\bench-summary.ps1 -Path bench-results\series-20261208-101500
```

## Methodology

`loadgen` ([loadgen: the load generator](architecture.md#loadgen-the-load-generator)) registers N devices with real tokens, gets a ticket for each, connects them over WebSocket to the worker named in the ticket, waits until every device has finished its connect-time replay, sends 3 warm-up alerts (not counted) and then the measured alerts, one every 500 ms, each covering all devices. For every delivery it records the time from **just before the `POST /alerts` request is sent** to **the moment the frame is decoded on the device's socket**, on one monotonic clock in one process, so there is no clock skew. That includes the coordinator (HTTP, database, NATS publish) and the worker's fan-out. It does not include real networks.

## The harness

`.\scripts\bench.ps1 -Devices 500 -Alerts 30` starts `docker-compose.scale.yml`: the coordinator and **two workers, each limited to 1 CPU**, on disjoint shards (worker A leases `tkrt` and `tkrw`, worker B leases `tkrs` and `tkrv`), with Postgres, Redis and NATS in Docker. `loadgen` runs on the host. The default center sits on the border of `tkrt` and `tkrs`, so devices land on both workers.

## Result

500 devices, 30 measured alerts every 500 ms. The saved result, including the machine's CPU and memory, is in `bench-results/`.

| Measure | Value |
|---|---|
| Devices connected | 500 (244 on worker A, 256 on worker B), 0 failed |
| Deliveries | 15,000 of 15,000 expected (100%), 0 duplicates |
| Delivery latency (request sent → frame received) | p50 **28.4 ms**, p90 66.5 ms, p99 203.7 ms, p99.9 269.3 ms, max 270.6 ms |
| `POST /alerts` response time | p50 46.0 ms, p90 113.4 ms, p99 400.9 ms |
| Offered load | about 1,000 deliveries per second for 14.8 s (500 devices × 2 alerts per second; **not** a ceiling) |

Frames reach the devices before the HTTP response returns, which is why delivery latency is lower than the `POST` time. The delivery tail follows the `POST /alerts` tail, which points at the coordinator path rather than the workers: the worker logs show fan-out to 50 sockets taking about 0.1 to 0.9 ms per shard. That reading comes from the logs; no separate experiment isolated it.

## Run-to-run variance

Single runs on this machine vary a lot, mostly in the tail. Five runs at this load (500 devices, 30 alerts every 500 ms), saved between 1 and 21 November 2026, gave:

| Measure | Median | Min | Max |
|---|---|---|---|
| Delivery p50 (ms) | 28.8 | 27.5 | 41.6 |
| Delivery p99 (ms) | 124.9 | 104.8 | 400.9 |
| `POST /alerts` p50 (ms) | 46.0 | 38.8 | 88.9 |

The median is stable within a few milliseconds; p99 differs by almost four times between the best and the worst run. These five runs measured different commits, and in two of them 57 and 64 of the 500 devices failed to connect, so they show the size of the noise, not a result. The [result](#result) above is the run from 1 November.

For a result that can be quoted with its spread, use `scripts\bench-repeat.ps1` ([Run the two-worker benchmark](#run-the-two-worker-benchmark)): every run in a series measures the same commit with the same settings, each run is saved with both, and the summary warns when runs are not comparable (different settings, commits or machines, or uncommitted changes). Each run reports its own percentiles; percentiles cannot be merged across runs, so the summary reports how each one varies between runs.

The devices registered by earlier runs stay in Postgres. They are not connected, so they receive nothing, but the dispatch path counts the devices in each targeted shard, and that count grows by `-Devices` with every run.

## What this does not show

- **Capacity.** One load level on one machine. Repeated runs show the variance at that level; they do not show where the system stops keeping up.
- **Higher device counts.** Earlier versions of this README listed results up to 5,000 devices; they described a previous design (token in the URL, no replay) and are not repeated. To extend the measurement: `.\scripts\bench.ps1 -Devices 1500 -IntervalMs 250`.
- **Separate hosts.** The load generator and the services shared one machine.
- **Real networks or TLS**, or behavior under load while a dependency fails (the outage tests in [Testing](testing.md#testing) use a handful of devices).
- **Registration speed.** Registering 64 devices at once took 0.6 to 2.5 s each on this machine, with sqlx warnings that waiting for a database connection exceeded two seconds. That is the setup path, not alert delivery, and it suggests a small database pool for a burst.
