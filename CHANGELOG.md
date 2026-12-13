# Changelog

What changed, grouped by milestone. There are no numbered releases: `main` is always the current version, and each commit's image is published as `ghcr.io/muaaztasawar/pulsegrid:sha-<commit>`. The work was done in phases; the phase numbers match the commit history.

## Unreleased

- **Phase 55, nightly load run:** a new workflow (`nightly-load.yml`) runs every night and on demand:
  - It installs the chart in a three-node kind cluster and starts three load agents as pods that prefer different nodes.
  - It drives the agents with `loadgen conduct` (3 × 1,000 devices by default).
  - It fails the night if a device fails to connect, an alert fails to send, fewer than 99.9% of the deliveries arrive, or p99 is over 1,500 ms.
  - The job summary compares the run with the previous night. The merged result is kept as an artifact in the format `bench-summary.ps1` reads.
  - The Dockerfile has a `loadgen` target for the load generator image.
  - See [Benchmarks](docs/benchmarks.md#nightly-load-run).
- **Phase 54, highly available dependencies:** `NATS_URL` may list the servers of a NATS cluster, and `NATS_STREAM_REPLICAS` keeps the alert stream on several of them. `REDIS_URL` may be `redis+sentinel://...`: the master is found through Sentinel, and a connection that sees the old master die, or come back as a replica, is discarded. The Postgres pool refuses connections to a read-only server and, on a lost connection or a refused write, drops every connection made before it, so it follows a failover endpoint to the new primary. These failures answer a retryable `503`. New `ha_test`: kills the NATS server leading the alert stream in a three-server cluster, the Redis master behind Sentinel, and the Postgres primary (with its address moved to the replica before promotion); each time the services carry on without a restart and keep what was acknowledged. `docker-compose.ha.yml`, `config.natsStreamReplicas` in the chart; [ADR 0013](docs/adr/0013-highly-available-dependencies.md).
- **Fix:** the mock identity provider in the sign-in tests makes its signing keys at test time; the key files were caught by the `*.pem` ignore rule, so CI could not build the tests.
- **Phase 53, dashboard sign-in (SSO):** with `OIDC_ISSUER_URL` set, people sign in to the dashboard through the organisation's OpenID Connect provider (authorization code with PKCE, state and nonce; the coordinator checks the ID token's signature, issuer, audience, expiry and nonce). The role comes from the person's groups through `OIDC_ROLE_MAP`, and someone in no mapped group is not let in. Sessions are `HttpOnly` cookies kept in Redis as hashes. Cookie requests that change something need `X-PulseGrid-CSRF: 1`. The audit trail names people as `sso:<username>` and records sign-in and sign-out. `POST /admin/sessions/revoke` ends every session. The Helm chart has `coordinator.sso`. Tested against a mock provider, including every kind of bad token, and against a real Keycloak; [ADR 0012](docs/adr/0012-dashboard-sign-in-with-openid-connect.md).
- **Phase 52, load tests across machines:** `loadgen agent` runs on each load machine and `loadgen conduct` drives them: every agent connects its devices, they start together, each times only the alerts it sent on its own clock, and the conductor adds the agents' HDR histograms (so merged percentiles are those of all samples) and counts every delivery across machines. `scripts/bench-cluster.ps1` saves cluster runs in the format `bench-summary.ps1` reads. A runbook for 10,000 devices and more in [Benchmarks](docs/benchmarks.md#across-several-machines-10000-devices). Plain `loadgen` works as before.
- **Fix:** `scripts/smoke.ps1` skips alerts replayed to its new device (from an earlier smoke test or `helm test` in the same area) and waits for its own; in the kind job it used to stop at the first replayed alert.
- **Phase 51, worker pools and autoscaling:** a worker can join a pool (`FANOUT_WORKER_SHARD_POOL`) instead of being given fixed shards. Members register in Redis, share the pool's shards out by rendezvous hashing, and hand shards over when a member joins or leaves: the old holder tells its devices `shard_moved`, releases the lease and nudges the others over NATS, and the devices reconnect to the new holder and replay what they missed. `{hostname}` in `WORKER_PUBLIC_URL` gives each pod its own address. The Helm chart runs pools as StatefulSets with an optional KEDA `ScaledObject` on connection count and per-pod ingress hosts; CI scales a pool in kind and checks that every shard is held exactly once at each size. New metrics for held shards, pool size, pool connections and handovers; [ADR 0011](docs/adr/0011-worker-pools-with-rendezvous-hashing.md).
- **Phase 50, Helm chart:** `deploy/helm/pulsegrid` runs the coordinator (replicas, disruption budget, optional autoscaling) and one pod per worker group, each holding its own shard prefixes; optional ingress, ServiceMonitor and in-cluster dependencies for development; a values schema and checks that refuse overlapping shards or missing secrets; a `helm test` that registers a device and gets it a ticket. CI installs the chart in kind on every push and runs `helm test`, the smoke test and a worker restart. See [Kubernetes](docs/kubernetes.md).
- **Fix:** an older build now starts against a database a newer build migrated, so rolling back across a release that added a migration works (it used to stop at startup on the unknown migration).
- **Phase 49, operator roles and key expiry:** each operator key has a role (viewer, dispatcher or admin; no role means admin, so existing lists keep working) and may have an expiry date, written in `OPERATOR_API_KEYS` as `name;role=viewer;expires=2027-03-31:key`. A role too low gets `403` and an expired key `401`; both are recorded in the audit trail, which now stores the role. Startup logs name expired and soon-to-expire keys, and two alert rules warn before an operator is locked out. The dashboard shows the key's role and turns off sending for a viewer.
- **Fix found by fuzzing:** a radius of NaN passed the radius checks (every comparison with NaN is false) and routed an alert to no shard at all. Routing, the SQL pre-filter and `Alert::new` now share one check that accepts only a finite radius above zero and up to 500 km. The input is kept as a fuzz seed.
- **Phase 48, metrics and dashboards:** HTTP metrics by route, end-to-end delivery lag, connections by shard, replay time, shard publish failures by shard, shards per alert, process and build-info metrics. New alert rules (delivery lag, slow replays, hot shard, crash loop; slow responses named by route), and a promtool test for every rule. A Grafana dashboard in the production overlay. A test that fails when a rule or a panel uses a metric the services do not export.
- **Phase 47, repository hygiene:** MIT licence, a security policy ([`SECURITY.md`](SECURITY.md)) and this changelog.

## December 2026: trustworthy results, deeper testing, documentation

- **CI fix:** the fuzz job builds for `x86_64-unknown-linux-gnu`; `serde_json` 1.0.157 fixes RUSTSEC-2026-0649, -0650 and -0659.
- **Phase 46, documentation:** the README is a short overview; detail moved to [`docs/`](docs/README.md), with [decision records](docs/adr/README.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md).
- **Phase 45, property tests and fuzzing:** 21 proptest properties (routing, geometry, wire formats, keys, tokens, replay) and six cargo-fuzz targets that run in CI. The property tests found that `f64` values did not survive JSON exactly; fixed with `serde_json`'s `float_roundtrip`.
- **Phase 44, named operators and audit trail:** named operator keys with rotation without downtime; every dispatch, revocation and deletion is recorded and readable at `GET /admin/audit`.
- **Phase 43, outage tests:** Postgres, Redis and NATS are each stopped and restarted under test; revocations are kept in Postgres so they survive Redis losing its data.
- **Phase 42, repeatable benchmarks:** `bench-repeat.ps1` runs a series and `bench-summary.ps1` reports the spread; results record their settings and commit.
- **Phase 41, cleanup:** removed empty Kubernetes manifests and a stray dashboard; the README matches the routing and TLS setup.
- **Phases 39 and 40:** the runbook catches up; the database password is a Docker secret.

## November 2026: production deployment and supply chain

- **Phases 35 to 38, secrets and errors:** a busy database pool returns a retryable `503`; secrets can be read from files and come from Docker secrets in production; `deploy.sh` refuses missing secret files.
- **Phases 33 and 34, supply chain:** the image is scanned with Trivy before it is published; GitHub Actions are pinned to commit SHAs and kept current by Dependabot.
- **Phases 26 to 32, single-server production:** Caddy with automatic TLS, a locked-down production overlay, image publishing to GHCR, Prometheus and Alertmanager with tested alert rules, verified and optionally encrypted off-server backups, a deploy script with automatic rollback, host and database monitoring.
- **Phases 20 to 25, CI and correctness:** pinned toolchain, CI with lint, unit, integration and image build; exact shard routing (only cells the circle reaches); `cargo audit` in CI; Compose services read their own configuration and wait for a healthy Postgres.
- **Phases 18 and 19:** a live dashboard (Server-Sent Events, Leaflet, strict CSP) and end-to-end tests of fanout, replay, security and resilience against real services.
- **Phase 17, scale harness:** the load generator uses tickets and several workers; a two-worker, CPU-limited benchmark (500 devices, 100% delivery).

## October 2026: the hardening rewrite

- **Phases 15 and 16, the worker:** one-time tickets, server-verified location, per-device distance filter, shard leases, control messages, durable replay from each device's acknowledgement cursor.
- **Phases 13 and 14, the coordinator:** library and binary split, validated configuration, operator keys, revocation, durable JetStream dispatch with parallel shard publish, alert lookup, retention.
- **Phases 9 to 12, foundations:** pinned toolchain and secret generator; Ed25519 or HS256 tokens, API keys, WebSocket tickets and the wire protocol in `domain`; retention and circle queries in Postgres; Redis stores, JetStream and a Prometheus registry.

## August and September 2026: first version

- **Phases 0 to 8:** the workspace, geohash shard routing, the Postgres, Redis and NATS adapters, device registration and alert dispatch, the WebSocket worker, the load generator, integration tests, rate limiting.
- **Follow-ups:** authenticated WebSockets, health and metrics endpoints, the Dockerfile and a first CI pipeline, and a 3-second NATS publish timeout that turns an outage into a fast `207` instead of a hang.
