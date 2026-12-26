# PulseGrid documentation

[← Back to the README](../README.md)

The [README](../README.md) explains what PulseGrid is and how to run it. These pages go into detail.

**Understand the design**

| Page | What it covers |
|---|---|
| [Architecture](architecture.md) | Components, the end-to-end flows as sequence diagrams, the repository layout and what each crate does |
| [Routing](routing.md) | How an alert circle becomes a set of geohash shards, and what that guarantees |
| [Data model and keys](data-model.md) | Postgres tables, Redis keys, NATS subjects and the JetStream stream |
| [Decision records](adr/README.md) | Why the main design choices were made, what they cost, and the alternatives |

**Use and run it**

| Page | What it covers |
|---|---|
| [API reference](api.md) | Every HTTP and WebSocket endpoint |
| [Configuration](configuration.md) | Every environment variable |
| [Security](security.md) | Device and operator authentication, and what is not covered |
| [Operations](operations.md) | Failure behavior, logs, metrics, health, and running several workers |
| [Production deployment](../deploy/PRODUCTION.md) | A single server with TLS, Prometheus, Alertmanager and backups |
| [Kubernetes](kubernetes.md) | The Helm chart: worker groups, ingress, secrets, `helm test`, and how CI tests it in kind |
| [Troubleshooting](troubleshooting.md) | Symptoms, causes and fixes |

**Work on it**

| Page | What it covers |
|---|---|
| [Contributing](../CONTRIBUTING.md) | Setting up, the checks a change must pass, and conventions |
| [Security policy](../SECURITY.md) | How to report a vulnerability |
| [Changelog](../CHANGELOG.md) | What changed, milestone by milestone |
| [Testing](testing.md) | Unit, integration, end-to-end, property and fuzz tests, and how to run them |
| [Benchmarks](benchmarks.md) | The load generator, 10,000 devices on separate hosts, the two-worker benchmark, results and their limits |
| [CI and containers](ci-and-containers.md) | The CI jobs, the image scan, the dependency audit, the Dockerfile and the Compose services |
