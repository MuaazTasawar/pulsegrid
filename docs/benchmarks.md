# Benchmarks

[← Back to the README](../README.md) · [All docs](README.md)

How to load-test PulseGrid, what was measured, and how far the numbers can be trusted.

> **Read this with the caveats.** There are two sets of numbers. [10,000 devices on separate hosts](#10000-devices-on-separate-hosts) was measured on seven small cloud machines in one private network. The older [result](#result) comes from **one Windows machine** where the load generator, Docker, the databases and the desktop shared the same CPUs, and is a single run; [run-to-run variance](#run-to-run-variance) shows how much such runs vary. Both show that the system works at the load that was offered. Neither is a capacity figure.

- [Run the load generator](#run-the-load-generator)
- [Run the two-worker benchmark](#run-the-two-worker-benchmark)
- [Across several machines (10,000+ devices)](#across-several-machines-10000-devices)
- [10,000 devices on separate hosts](#10000-devices-on-separate-hosts)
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

## Across several machines (10,000+ devices)

One machine runs out of CPU, sockets or ephemeral ports long before the services do, and it measures the services and itself at once. For larger runs, several **load machines** each run a `loadgen agent`, and one `loadgen conduct` drives them together.

### How the numbers stay honest

- **No clock is shared between machines.** Each agent times only the alerts it sent itself, from just before its own `POST /alerts` to the frame on its own devices, on its own monotonic clock. Machines with clocks seconds apart still report correct latency.
- **Every delivery is counted.** Every alert covers every device of every machine (all agents get the same centre and radius), and each agent counts which alerts reached which of its devices, whoever sent them. The conductor expects each measured alert on every connected device.
- **Percentiles are merged, not averaged.** Agents send their HDR histograms (V2, compressed, base64), and the conductor adds them: the merged p99 is the p99 of all samples. Each machine's own percentiles are reported too, so one slow load machine stands out.
- **All machines start together**: the conductor waits until every agent has connected its devices and finished their replay, then starts them all. If one fails before the start, the others are reset (their devices deleted) and the run is abandoned.
- The **window** (and so deliveries per second) is the longest of the agents' windows, which assumes they start within a few milliseconds of each other.

### What each process needs

| Process | Where | Command |
|---|---|---|
| Agent | each load machine | `loadgen agent --coordinator http://<coordinator>:8090 --operator-key <dispatcher key> --listen 0.0.0.0:9600` with `LOADGEN_TOKEN` set |
| Conductor | any machine that reaches the agents (a load machine is fine) | `loadgen conduct --agent http://<load-1>:9600 --agent http://<load-2>:9600 --devices 5000 --alerts 30 --interval-ms 1000 --lat 24.7852` with the same `LOADGEN_TOKEN` |

| Flag | Default | Meaning |
|---|---|---|
| `agent --listen` | `0.0.0.0:9600` | Where the agent listens for the conductor |
| `agent --token` / `LOADGEN_TOKEN` | required | Shared secret, at least 16 characters, sent as `X-Loadgen-Token` |
| `agent --name` | host name | The machine's name in reports |
| `conduct --agent` | required, repeatable | Each agent's address |
| `conduct --prepare-timeout-secs` | `900` | Longest wait for every agent to connect its devices |
| run flags (`--devices`, `--alerts`, `--interval-ms`, ...) | as above | The same for every agent; **counts and rates are per agent** |

The coordinator address and operator key are the agent's own settings: a conductor can choose how much load an agent makes, never where it goes. The agent's API is plain HTTP; run it on a private network, or behind an SSH tunnel, and allow port 9600 only from the conductor. Generate a token with `openssl rand -hex 24`.

`.\scripts\bench-cluster.ps1 -Agents http://<load-1>:9600, http://<load-2>:9600 -Devices 5000` runs the conductor, prints the result and saves it under `bench-results\cluster-<timestamp>.json` in the same format as `bench.ps1`, so `bench-summary.ps1` summarises a series of cluster runs too.

### Runbook: 10,000 devices and up

**1. The services.** Run them on hosts of their own, away from the load machines.

- Workers: a [pool](kubernetes.md#worker-pools-and-autoscaling) (or groups) whose shards cover the test area. The centre `24.7852, 67.0011` with a 3 km spread falls in `tkrt` and `tkrs`. It is the default of `bench-cluster.ps1`, but not of `loadgen` itself, whose own default lies in `tkrt` alone: pass `--lat 24.7852` when calling `loadgen conduct` directly, and check in the result (`devices_per_worker`) that every worker has devices; to spread devices over more workers, widen `--spread-meters` (and `--radius-meters`, at least 1/0.9 of it) or move the centre so the circle covers more shards ([Routing](routing.md)). A worker only parallelises across shards, so 10,000 devices in one shard all land on one worker.
- `RATE_LIMIT_DISABLED=true` on the coordinator and the workers, or registration and connects are throttled per address (each load machine is one address).
- The open-file limit of every worker and the coordinator must exceed its connections: `ulimit -n 65536`, or `nofile` in Docker / Kubernetes.
- Postgres: registration writes one row per device, and each coordinator has a pool of 20 database connections. With many agents at `--setup-concurrency 128`, registration queues on that pool: run more coordinator replicas (and give Postgres the `max_connections` for them), or expect slow setup. Setup time is not part of the measured latency.

**2. The load machines.** About 5,000 devices per machine is a comfortable start; each device is one WebSocket.

- Linux: `ulimit -n 65536`, and `sysctl -w net.ipv4.ip_local_port_range="1024 65535"`, because each connection to one worker address uses one ephemeral port.
- Windows: `netsh int ipv4 set dynamicport tcp start=10000 num=55535` (as administrator) for the same reason.
- Build once: `cargo build --release -p loadgen`, and copy `target/release/loadgen` to each machine.

**3. Start the agents** on every load machine:

```bash
export LOADGEN_TOKEN=<token>
./loadgen agent --coordinator http://<coordinator>:8090 --operator-key <dispatcher key> --listen 0.0.0.0:9600
```

**4. A small run first**, to prove the wiring (every agent reaches the coordinator and the worker URLs in the tickets; the conductor reaches every agent):

```bash
loadgen conduct --agent http://<load-1>:9600 --agent http://<load-2>:9600 --devices 100 --alerts 5 --lat 24.7852
```

The delivery ratio must be 100%. If a device cannot connect, the agent's errors name the reason (`no worker owns this device's shard`, refused registrations, connection errors).

**5. Step up**, watching the services' dashboards (delivery lag, dropped alerts, connections by shard, CPU) between runs:

| Step | Agents × devices | Total |
|---|---|---|
| 1 | 2 × 1,000 | 2,000 |
| 2 | 2 × 5,000 | 10,000 |
| 3 | 4 × 5,000 | 20,000 |

Each alert reaches every device, so deliveries per second are about (agents × 1000 / `--interval-ms`) × total devices. At 2 × 5,000 devices and one alert per agent per second that is 20,000 deliveries a second: raise `--interval-ms` before raising devices if dropped alerts appear.

**6. Read the result.**

- A delivery ratio under 100% comes with `pulsegrid_worker_alerts_dropped_total` rising (a device's queue was full) or devices that disconnected; compare per worker.
- A load machine whose own p99 is far above the others is overloaded itself; spread its devices over more machines rather than trusting its numbers.
- Repeat each step a few times (`bench-cluster.ps1` with `-OutFile bench-results\series-x\run-N.json`, then `bench-summary.ps1 -Path bench-results\series-x`) before quoting it.

Step 2, with four agents of 2,500 devices each, was measured on separate hosts: see [the result](#10000-devices-on-separate-hosts). 20,000 devices and more have not been measured.

## Nightly load run

`.github/workflows/nightly-load.yml` runs a multi-agent load test every night (02:23 UTC) and on demand from the Actions tab, so a change that breaks delivery under load, or makes it markedly slower, is noticed the next morning instead of at the next manual benchmark.

**What it runs.**

1. It builds the service image and the load generator image. The load generator image is the Dockerfile's `loadgen` target; the default image does not contain it.
2. It creates a three-node kind cluster (`deploy/loadtest/kind-config.yaml`).
3. It installs the chart with `deploy/helm/pulsegrid/ci/load-values.yaml`: two coordinators, two worker groups, and in-cluster Postgres, Redis and NATS. The workers' public URLs are their in-cluster service addresses, because the devices run in the same cluster.
4. `deploy/loadtest/nightly.sh` starts the load agents. They run as a StatefulSet (`deploy/loadtest/agents.yaml`) whose pods prefer different nodes, and they share a token made for the run.
5. The script runs `loadgen conduct` as a Job against the agents, exactly as in [Across several machines](#across-several-machines-10000-devices).

**What it keeps.**

- The merged result is checked by `scripts/nightly-report.ps1` and saved in the format `bench-summary.ps1` reads.
- The saved result is kept for 90 days as the artifact `nightly-load-result`.
- The pod logs are kept for 14 days as `nightly-load-logs`.
- The job summary shows a table of the run next to the previous successful night, with the change in throughput and latency, and one line per agent.

**When it fails.** The run fails if any of these happens:

- a device fails to connect;
- an alert fails to send;
- fewer than 99.9% of the expected deliveries arrive;
- the merged p99 delivery latency is above 3,000 ms.

**Where the devices are.** The run is centred on `24.7852, 67.0011` (`LAT`, `LON`), the border of shards `tkrt` and `tkrs`, so each of the two workers holds about half of the devices. The summary lists the devices per worker.

**Setup retries.** Like a real device, loadgen tries a setup step again after a short pause (up to four tries, from 250 ms, doubling) when the services answer that it is temporary: `429`, `502`, `503` or `504`, or no worker holding the device's shard yet, or the connection was refused or dropped. A step that timed out is not retried, because it may have happened: registering twice would leave a device behind. The number of retried steps is in the result (`setup_retries`) and in the summary table. A device counts as failed only when its last try fails too. The agents also connect their devices 16 at a time (`SETUP_CONCURRENCY`), because the run measures delivery, not a connection storm.

**Settings.** By default the run uses 3 agents × 1,000 devices, with 40 measured alerts per agent, one every 500 ms. A manual run can change the agent count, the devices per agent, the alerts, the interval and the p99 limit.

**What the numbers mean.** Everything shares one GitHub-hosted runner: the services, their dependencies and the agents, on the same few cores. The absolute latencies therefore describe that runner, not production hardware, and vary from night to night with the runner's neighbours. Read the trend across nights (download several `nightly-load-result` artifacts into one folder and run `bench-summary.ps1 -Path` on it), not a single night. The p99 limit is set well above a normal night, so that only a real slowdown fails the run. In rehearsals at the default size (about 18,000 deliveries a second on four shared CPUs), p99 ranged from 0.7 to 2.2 seconds between identical runs. Tighten the limit (the `max_p99_ms` input, or `MAX_P99_MS` in the workflow) once a few weeks of nightly results show the runner's usual range.

**Run it locally.** With the two images loaded into a kind cluster (or any cluster that has them) and the chart installed as `pg` with `load-values.yaml`:

```bash
AGENTS=3 DEVICES_PER_AGENT=1000 ALERTS=40 bash deploy/loadtest/nightly.sh result.json
```

```powershell
pwsh scripts/nightly-report.ps1 -Result result.json -Out nightly/run.json -Agents 3 -DevicesPerAgent 1000 -Alerts 40
```

## Failures under load

After the load run, the nightly workflow makes four runs in which something fails while all devices are connected. Each run has its own result, and the job summary has one line per failure.

| Failure | What happens |
|---|---|
| `worker` | One of the two workers is killed. About half of the devices lose their connection |
| `redis` | Redis is killed and loses what it had not saved: tickets, leases, replay cursors |
| `nats` | The NATS server is killed. Its stored alerts are still there afterwards |
| `nats-data` | The NATS pod is deleted together with its stored alerts |

**How it fails.** `deploy/loadtest/fail.sh` kills the process with `SIGKILL` through the node's container runtime, as a crash or the out-of-memory killer would, 20 seconds after the agents started (`FAIL_AFTER_SECS`). Nothing gets a chance to close connections or release leases. Kubernetes then restarts it.

**What the devices do.** The agents run with `--reconnect`: a device that loses its connection asks for a new ticket and connects again, with pauses that double from 250 ms to 5 s and are shortened at random. It acknowledges what it receives, as a real device does. Except in the `worker` run, each agent also drops two connections a second on purpose (`--drop-per-sec`), so that some device always needs a ticket; with Redis down, only those notice.

**What must hold.** `scripts/failure-report.ps1` fails the night if:

- an alert that was accepted in full (`200`) is missing on any device, live or replayed;
- a device is not back and caught up at the end;
- a device needed more than 60 seconds for that, or no alert could be sent for more than 60 seconds.

Alerts refused during the failure (`207` or an error) are counted and allowed: the caller was told, and would send them again.

**What is measured.**

- *Back after*: from losing the connection to having a new one.
- *Caught up after*: from losing the connection to the end of the new connection's replay, so how long the device was without alerts.
- *No sending for*: from the first refused alert to the next accepted one.

In runs other than `worker` the times mostly describe the connections dropped on purpose. The agents send less here than in the load run, one alert every 2 seconds each, so that a device that is away for half a minute misses fewer alerts than one replay sends (`REPLAY_MAX_ALERTS`, 50).

**A local rehearsal.** Before the first night, the four failures were run in a two-node k3d cluster on a developer machine, with 2 agents × 200 devices and 45 measured alerts each. All four passed: 36,000 of 36,000 deliveries arrived after each of the first three failures, and 33,600 of 33,600 after the fourth.

| Failure | Connections lost | Caught up after, max | Alerts refused | No sending for |
|---|---:|---:|---:|---:|
| `worker` | 205 | 22.7 s | 0 | 0 s |
| `redis` | 0 | 4.6 s | 0 | 0 s |
| `nats` | 0 | 2.0 s | 0 | 0 s |
| `nats-data` | 0 | 9.0 s | 6 | 9.3 s |

The worker in that run had been killed once before, so Kubernetes waited about ten seconds before restarting it. When it was killed for the first time, every device was back and caught up within 6.1 seconds. Without its data, NATS refused alerts until the services had made the stream again. Killing Redis or NATS dropped no device connection. Other work shared the machine, so read the times as an example, not as measurements.

The rehearsal also found a fault in the script itself: agents left over from the previous run kept that run's token and refused the next one. Each run now starts its own agents.

**Run one locally**, against a kind or k3d cluster prepared as above:

```bash
FAILURE=worker ALERTS=45 INTERVAL_MS=2000 bash deploy/loadtest/nightly.sh failures/worker.json
```

```powershell
.\scripts\failure-report.ps1 -Path failures -Failures worker
```

## 10,000 devices on separate hosts

Measured on 26 December 2026 with commit `5ac344c`, following the [runbook](#runbook-10000-devices-and-up). **Every alert reached every device in every run**: 1,200,000 of 1,200,000 deliveries, no duplicates, no device that failed to connect.

**The machines.** Seven AWS EC2 instances in one availability zone (`eu-north-1`), 2 vCPUs each, Amazon Linux 2023, everything in Docker with host networking:

| Machines | Type | Role |
|---|---|---|
| 1 | `m7i-flex.large` (8 GB) | Coordinator, Postgres, Redis, NATS |
| 2 | `c7i-flex.large` (4 GB) | One worker each, on shards `tkrt` and `tkrs` |
| 4 | `c7i-flex.large` (4 GB) | One load agent each, 2,500 devices |

**The load.** 10,000 connected devices and 120 measured alerts per run (30 per agent), each to all devices. The agents start together and send at the same interval, so the alerts arrive **four at a time**: a group is 40,000 messages to deliver at once. *Slow* is one group every 4 seconds, *fast* one every second.

Three runs of each; the median, with the lowest and highest run in brackets:

| | Two workers, slow | Two workers, fast | One worker, slow | One worker, fast |
|---|---|---|---|---|
| Deliveries per second | 10,339 | **41,284** | 10,333 | 41,238 |
| Delivery p50 (ms) | 39.2 (38.3 to 39.5) | **37.8** (37.8 to 38.0) | 66.3 (64.3 to 66.6) | 64.0 (63.3 to 64.1) |
| Delivery p90 (ms) | 65.9 (65.1 to 67.1) | **61.7** (61.0 to 62.3) | 105.3 (103.1 to 106.7) | 100.9 (100.9 to 103.4) |
| Delivery p99 (ms) | 83.9 (82.5 to 87.1) | **77.8** (72.7 to 80.1) | 129.1 (129.0 to 130.8) | 128.0 (126.0 to 128.8) |
| Slowest delivery (ms) | 101.5 (97.7 to 111.7) | **102.3** (100.0 to 108.9) | 334.3 (328.7 to 335.6) | 164.2 (159.9 to 165.0) |
| `POST /alerts` p50 (ms) | 24.5 (24.4 to 25.5) | **25.4** (24.9 to 25.9) | 16.7 (16.6 to 17.0) | 17.1 (16.2 to 18.3) |

With two workers the devices were split almost evenly (4,927 to 5,073 on each). With one worker all 10,000 were in shard `tkrt`; the second worker was running but had none.

**What it shows**

- **A second worker with a shard of its own cuts the delivery time by 35 to 41%** (p50 and p99). That fits how a worker sends: the messages of one shard go out one after the other, and only different shards run side by side, so a device mostly waits for its place in the queue.
- **Four times the rate did not make deliveries slower.** The processors were far from busy: over 5-second averages during the first fast run of each kind, each of the two workers used 5 to 9%, a single worker 10 to 15%, and the machine with the coordinator and the databases 3 to 6%. Averages this long hide the short burst while a group is being delivered.
- **Connecting is the heavy part.** While 10,000 devices registered and connected, the coordinator's machine was at 90 to 100%. That is not part of the times above.

**2,000 devices** (4 agents of 500, one worker, slow, three runs): p50 14.9 ms (14.8 to 15.4), p99 68.3 ms (66.9 to 69.2), 240,000 of 240,000 deliveries each time.

**How far to trust it**

- It is not the maximum: no run was pushed until something gave way.
- `flex` instances do not promise full speed all the time. The hypervisor took no processor time away in the first series (`steal` was 0 on all seven machines), but larger, fixed-speed machines may behave differently.
- The network was one data centre without TLS. Real devices add the delay of their own connection.
- Each run lasted 30 seconds to 2 minutes, with rate limits off. Nothing failed during the runs; [Failures under load](#failures-under-load) covers that, with fewer devices.
- The figures were read from the merged JSON reports before the machines were deleted; the reports themselves are not in the repository.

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

- **Capacity.** One load level on one machine, and two rates at 10,000 devices on separate hosts. Repeated runs show the variance at those levels; they do not show where the system stops keeping up.
- **Higher device counts and separate hosts.** Earlier versions of this README listed results up to 5,000 devices; they described a previous design (token in the URL, no replay) and are not repeated. More than 10,000 devices have not been measured; the [multi-machine runbook](#across-several-machines-10000-devices) covers larger runs.
- **Real networks or TLS**, or behavior under load while a dependency fails (the outage tests in [Testing](testing.md#testing) use a handful of devices).
- **Registration speed.** Registering 64 devices at once took 0.6 to 2.5 s each on this machine, with sqlx warnings that waiting for a database connection exceeded two seconds. That is the setup path, not alert delivery, and it suggests a small database pool for a burst.
