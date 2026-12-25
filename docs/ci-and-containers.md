# CI and containers

[← Back to the README](../README.md) · [All docs](README.md)

What runs on every push, how the image is built, scanned and published, and the Compose services.

- [GitHub Actions](#github-actions)
- [Nightly load run](#nightly-load-run)
- [Dependency audit](#dependency-audit)
- [Keeping the actions up to date](#keeping-the-actions-up-to-date)
- [Dockerfile](#dockerfile)
- [Docker Compose services](#docker-compose-services)

## GitHub Actions

`.github/workflows/ci.yml` runs on every push and pull request to `main`. A newer push to the same branch cancels the older run. Every job except fuzzing uses the Rust version pinned in `rust-toolchain.toml` (1.97).

```mermaid
flowchart LR
    P["push / pull request"] --> L["lint<br/>cargo fmt --check<br/>cargo clippy -D warnings"]
    P --> U["unit + property tests<br/>every crate except<br/>integration-tests"]
    P --> I["integration + end-to-end<br/>testcontainers (Docker)"]
    P --> F["fuzzing<br/>nightly, 1 min per target"]
    P --> X["deployment files<br/>shellcheck, script tests,<br/>config validation"]
    P --> K["helm chart in kind<br/>lint, install,<br/>helm test, smoke test"]
    L --> D["docker image<br/>build, Trivy scan, push<br/>(pushes to main only)"]
    U --> D
    I --> D
```

| Job | What it does |
|---|---|
| **Format and lint** | `cargo fmt --all -- --check`, then `cargo clippy --workspace --all-targets -- -D warnings` |
| **Unit tests** | `cargo test --workspace --exclude integration-tests`: the unit tests and the property tests; then `npm test` in `clients/js`, the tests of the JavaScript client |
| **Integration and end-to-end tests** | `cargo test -p integration-tests` on GitHub's Ubuntu runners, which have Docker; each test starts its own containers, so this is the slowest job. One of them runs the JavaScript client, with Node 22 |
| **Fuzzing** | Builds the targets in `fuzz/` with a pinned nightly toolchain (cargo-fuzz needs one) and runs each for 60 seconds, starting from its seeds in `fuzz/seeds/`. If a target crashes, the job fails and prints the crashing input in base64 |
| **Deployment files** | `shellcheck` on the deploy and backup scripts; the tests of `deploy/deploy.sh` (against a fake `docker`) and of the backup and restore scripts (against fake Postgres tools); `docker compose config` for the base file and both overlays; `caddy validate` on the Caddyfile; `promtool check config` and `promtool test rules` for Prometheus and its alert rules; `amtool check-config` for Alertmanager |
| **Helm chart in kind** | Installs Helm and kind (pinned by SHA-256), lints the chart, checks that bad values are refused for the right reason, builds the image, installs the chart in a kind cluster with two coordinators, two worker groups and in-cluster dependencies, runs `helm test`, runs `scripts/smoke.ps1` through port-forwards, then restarts a worker group and tests again. See [Kubernetes](kubernetes.md#how-ci-tests-the-chart) |
| **Docker image** | Pushes to `main` only, after lint, unit and integration have passed. Builds the image, scans it with Trivy, and only then pushes it to the GitHub Container Registry |

**The image is scanned before it is published.** The build is loaded locally, saved to a tar file and scanned with [Trivy](https://trivy.dev) for HIGH and CRITICAL vulnerabilities that have a fix (`--ignore-unfixed`). A finding fails the job, so an image with a known fixable vulnerability never becomes `latest`. Trivy is downloaded from its release page and checked against a pinned SHA-256 rather than run through a third-party action. A finding that does not apply goes in `.trivyignore`, with the reason written above it. The push step then rebuilds from the cache, so what is pushed is what was scanned.

**Image tags.** `ghcr.io/muaaztasawar/pulsegrid:sha-<short commit>` for each commit (what to pin and roll back to) and `:latest` for the newest `main`. The build also passes the full commit in as `PULSEGRID_COMMIT`, so a running service reports it in its `pulsegrid_build_info` metric. The Debian packages in the runtime stage are refreshed on every CI build (the `PACKAGES_REFRESH` build argument changes the layer's cache key), so security updates are not held back by the cache.

## Nightly load run

`.github/workflows/nightly-load.yml` runs every night at 02:23 UTC and on demand. It installs the chart in a three-node kind cluster, drives three load agents with `loadgen conduct`, checks the merged result against thresholds, compares it with the previous night, and keeps it as an artifact. Then it kills a worker, Redis and NATS in turn while devices are connected, and checks that every device comes back and no accepted alert is missing. See [Benchmarks](benchmarks.md#nightly-load-run).

## Dependency audit

`.github/workflows/audit.yml` runs `cargo audit` against the RustSec advisory database when `Cargo.lock` changes, every Monday at 03:17 UTC (new advisories appear without any change to the code), and on demand. Accepted advisories are listed in `.cargo/audit.toml` with their reason.

## Keeping the actions up to date

Every action is pinned to a full commit SHA, with its tag in a comment. Dependabot (`.github/dependabot.yml`) proposes updates weekly and waits 14 days after a release before proposing it, so a broken or compromised release has time to be noticed first.

## Dockerfile

Two stages make the service image:

1. **Builder** (`rust:1.97-slim-bookworm` + `pkg-config`, `libssl-dev`): `cargo build --release --locked -p api-coordinator -p fanout-worker`. The image already holds the pinned compiler, so the build removes `rust-toolchain.toml` (otherwise rustup would download the components again). **BuildKit cache mounts** keep the downloaded crates and the compiled dependencies between builds, so a rebuild recompiles only what changed; the binaries are copied out inside the same step because cache mounts are not part of the image.
2. **Runtime** (`debian:bookworm-slim` + `ca-certificates`): copies both binaries into `/usr/local/bin` and runs as a **non-root user** (uid 10001). Nothing needs root: the ports are above 1024 and nothing is written to disk.

A third stage, **`loadgen`**, is built only when asked for (`docker build --target loadgen -t pulsegrid-loadgen .`). It holds the load generator, for load tests run inside a cluster, such as the [nightly load run](benchmarks.md#nightly-load-run). It also runs as uid 10001, and its entry point is `loadgen`. The default build (the last stage) does not include it.

One image holds both binaries; **which one runs is chosen by the `command:`** (`api-coordinator` or `fanout-worker`) in Compose. The dashboard is embedded in the coordinator binary. A cold build is a full release compile: about 17 minutes on the author's machine.

## Docker Compose services

| Service | Image | Ports | Notes |
|---|---|---|---|
| `postgres` | `postgres:16-alpine` | `5435:5432` | User/password/db all `pulsegrid`; named volume `pgdata` |
| `redis` | `redis:7-alpine` | `6382:6379` | |
| `nats` | `nats:2-alpine` | `4222:4222` | Started with JetStream (`-js`) and a storage volume |
| `api-coordinator` | built locally | `8090:8090` | `depends_on` the three above |
| `fanout-worker` | built locally | `8081:8081` | `depends_on` the three above |

`depends_on` only orders container *start*; it does not wait for readiness, so the apps may need a restart if they race Postgres on first boot.

`docker-compose.scale.yml` is an **overlay** used with the base file: it overrides the coordinator's connection URLs for containers, applies a 1-CPU limit to it, and adds `worker-a` (port 8081, shards `tkrt,tkrw`) and `worker-b` (port 8082, shards `tkrs,tkrv`), also limited to 1 CPU each. Rate limits are switched off in it, because one load generator on one IP would otherwise be throttled; never do that outside a benchmark. `bench.ps1` drives it.
