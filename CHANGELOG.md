# Changelog

What changed, grouped by milestone. There are no numbered releases: `main` is always the current version, and each commit's image is published as `ghcr.io/muaaztasawar/pulsegrid:sha-<commit>`. The work was done in phases; the phase numbers match the commit history.

## Unreleased

- **Phase 71, a new README with a video:**
  - The README opens with a recording of a real alert, and has screenshots, a benchmark summary and short sections on the API, configuration, security and production. The recording and the pictures are in `docs/media`.
  - The scheduled-alert test waits until the delivery record is stored. It could look a moment too early and fail in CI, although the alert had arrived.

- **Phase 70, 10,000 devices on separate hosts:**
  - The benchmarks page has results for 10,000 connected devices, measured on seven small cloud machines. All 1,200,000 messages of every run arrived, none twice, at up to about 41,000 deliveries a second. With two workers half of them took under 38 ms and 99% under 78 ms (medians of three runs).
  - A second worker with a shard of its own cut the delivery time by 35 to 41% compared with one worker with all devices.
  - The runbook now passes the centre that spreads devices over two shards. Without it, `loadgen conduct` put every device on one worker.

- **Phase 69, enrolment keys in the dashboard:**
  - Admins can make, list and revoke enrolment keys in the dashboard, which until now took the API. A new key is shown once, with a button to copy it, and stops working after 30 days unless another time is chosen.
  - Revoking a key can also cut off every device that registered with it. An admin of an organisation sees only its keys; whoever runs the deployment chooses the organisation a key is for.

- **Phase 68, safer sign-in:**
  - **Security fix:** a dashboard sign-in can only be finished in the browser that started it. Until now someone could stop at the last step of their own sign-in and send that link to a colleague, who would then have worked in the sender's account without noticing. Sign-ins under way during the upgrade have to be started again.
  - An admin of an organisation can end the dashboard sessions of that organisation with `POST /admin/sessions/revoke`, which was refused before. Whoever runs the deployment can do so with `?org=acme`. Upgrade every coordinator first: older ones do not notice that one organisation's sessions were ended.
  - `pulsegrid_sso_sign_ins_total` has the outcome `other_browser`. See [ADR 0012](docs/adr/0012-dashboard-sign-in-with-openid-connect.md).

- **Phase 67, sign-in for each organisation:**
  - `OIDC_ROLE_MAP` takes `group=role@organisation`, so people who sign in to the dashboard work in the organisation of their group. A role without `@` is for the whole deployment, as before. Someone with a role in several is asked where they want to work; `/dashboard/login?org=acme` goes there directly.
  - The dashboard shows whoever runs the deployment which organisation an alert is for, and lets them send one to a single organisation and show only its devices on the map (`GET /dashboard/devices?org=`). Operators of an organisation are told that only its devices get their alerts. Connecting with another operator's key clears what the page showed the one before.
  - After limiting a group to an organisation, end the sessions from before with `POST /admin/sessions/revoke`. See [Several organisations](docs/security.md#several-organisations).

- **Phase 66, several organisations on one deployment:**
  - An operator key can belong to an organisation: `ann;org=acme:<key>`. Its operator sees and changes only that organisation's alerts, devices, enrolment keys, live deliveries and audit entries; anything else is answered `404`. Keys without `org` run the whole deployment, as before.
  - Devices belong to the organisation of the enrolment key they registered with. An organisation's alert, its updates and its cancellation reach only its devices, live and by replay. An alert without one still reaches everyone.
  - `POST /alerts` and `POST /admin/enrolment-keys` take `org`, for operators of the whole deployment.
  - A replay keeps the newest 500 alerts meant for the device, not the newest 500 of its shard, so one organisation cannot push out another's.
  - Migration 0012. Upgrade every coordinator and worker before using organisations: older workers deliver to everyone. See [Several organisations](docs/security.md#several-organisations) and [ADR 0021](docs/adr/0021-several-organisations.md).

- **Phase 65, device client library:**
  - [`clients/js`](clients/js/README.md): registers a device, keeps it connected, follows its shard, and hands an app each alert once, acknowledged only after the app has handled it. No dependencies, with TypeScript types and a file store for Node.
  - `POST /devices/token` gives a device a new token before the old one expires. Until now a device was refused 30 days after it had registered. `POST /devices/register` also answers `token_expires_in_secs`.
  - A device may send `{"type":"ping"}` over its WebSocket and gets `{"type":"pong"}`, so an app can tell a dead connection from a quiet one.
  - CI runs the client's tests, alone and against the real services, with Node 22. See [ADR 0020](docs/adr/0020-a-device-client-library.md).

- **Phase 64, areas of several shapes and across longitude 180:**
  - `POST /alerts` takes `polygons`, up to 20 polygons with 500 corners together, for one alert that covers, say, several islands. Devices inside any of them get it. The whole area must fit within 500 km of its centre.
  - A polygon may cross longitude 180: an edge takes the shorter way round. It was refused before.
  - Such alerts are delivered and stored with `polygons` instead of `polygon`, which workers and coordinators of the version before treat as the circle around the area. Migration 0011 adds one column. See [ADR 0019](docs/adr/0019-areas-of-several-shapes-and-longitude-180.md).
  - The dashboard has **Add another shape**, and draws shapes, shards and devices across longitude 180 in one piece. `GET /dashboard/devices?polygon=` takes several polygons with `|` between them.

- **Phase 63, alerts in several languages:**
  - `POST /alerts` takes `translations`, a title and message by language tag, and `language` for the main text. A device that connects with `&lang=ur` gets only the text that suits it, live and by replay: its language, a variant of it, or the main text. A device that does not say gets all of them. See [ADR 0018](docs/adr/0018-alerts-in-several-languages.md).
  - `PATCH` replaces the translations or removes them with `{}`. A new title or message for an alert with translations is refused unless new translations come with it, so no device keeps the old wording.
  - The dashboard has **Add a translation**. Migration 0010 adds two columns.

- **Phase 62, scheduled alerts:**
  - `POST /alerts` takes `send_at`, at most 30 days ahead. The alert is stored and answered with `202` and `"status":"scheduled"`; every coordinator looks for due alerts once a second, and one of them sends it. Its send time becomes its `created_at`, and an expiry counts from it. Shards that cannot be reached are tried again every 5 seconds until the alert is sent, cancelled or expired.
  - Until it is due, `PATCH` changes it in place (still revision 1) and can move `send_at`; cancelling it means no device is ever told. Once sent, it changes like any other alert. `GET /alerts` shows `scheduled`, `send_at` and `sent_at`.
  - The dashboard has **Send: at a set time**, shows scheduled alerts with their time, and can cancel them. New metrics `pulsegrid_alerts_scheduled_total` and `pulsegrid_scheduled_alerts_sent_total`. Migration 0009 adds four columns and an index. See [ADR 0017](docs/adr/0017-scheduled-alerts.md).

- **Phase 61, dashboard fixes:** each polygon corner is marked with a dot, so the first one or two clicks show on the map before there is a shape. The delivery tooltip says "outside the area" instead of "outside the circle", and the README and architecture docs describe drawing a polygon and the **Show devices in area** button.

- **Phase 60, polygon alert areas:**
  - `POST /alerts` takes `polygon`, a list of 3 to 100 `[lat, lon]` corners, instead of `lat`, `lon` and `radius_meters`. The alert goes to the shards the polygon reaches, and the workers and replays deliver to the devices inside it. Edges are straight lines on the map, so what is drawn on the dashboard is what gets the alert.
  - The dashboard can draw a polygon: choose **polygon** as the area and click its corners. Showing devices works for both shapes; `GET /dashboard/devices` takes `polygon=lat,lon;lat,lon;...`.
  - A polygon alert also carries a circle around it in `center` and `radius_meters`, so clients and workers of an earlier version still work: they treat it as that circle. Migration 0008 adds one column. See [ADR 0016](docs/adr/0016-polygon-alert-areas.md) and [routing](docs/routing.md#polygons).

- **Phase 59, failures under load:**
  - After the nightly load run, a worker, Redis and NATS are killed in turn while all devices are connected, and once NATS loses its stored alerts too. The night fails if an accepted alert is missing on any device, or if a device is not back and caught up within 60 seconds. The job summary shows how long each recovery took. See [Failures under load](docs/benchmarks.md#failures-under-load).
  - loadgen has `--reconnect`: devices that lose their connection come back like real ones, acknowledge what they receive, and the report says how long they were without alerts. `--drop-per-sec` drops connections on purpose.
  - loadgen counts an alert answered with `207` as failed to send. Before, it expected such an alert on every device.
- **Three fixes found while preparing it:**
  - **Alerts were lost when only a worker lost NATS.** The worker's devices stayed connected and never asked for what was sent in the meantime. The worker now reads it from the stream once it is back, and sends it. `pulsegrid_worker_alerts_caught_up_total` counts these.
  - **Missed alerts were not replayed in a busy shard.** A replay read at most 500 stored messages, starting a minute before the device's last acknowledgement. With more than about eight alerts a second, the device was told the replay was complete without getting any. It now reads to the end and keeps the newest.
  - **After NATS lost its data, every dispatch answered `207`** until a service was restarted. The services now make the alert stream again when they reconnect.
- **Docker build:** fuzzing output (`fuzz/`) and local database dumps (`backups/`) are no longer sent to the image build. After fuzzing locally that was over 1 GB.
- **Phase 58, controlled device registration:**
  - An admin makes enrolment keys with `POST /admin/enrolment-keys`, lists them with `GET /admin/enrolment-keys` and revokes them with `POST /admin/enrolment-keys/{id}/revoke`. A key can expire and be limited to a number of devices, and is shown only when it is made; only its hash is stored.
  - With `DEVICE_ENROLMENT=key` a device sends a key in `X-Enrolment-Key` to register. The limit holds exactly when many devices register at once. A refusal is `401` and does not say why, and `pulsegrid_device_registrations_refused_total` counts refusals.
  - Revoking a key with `"revoke_devices": true` also revokes the devices that registered with it, tells them and closes their sockets.
  - Making and revoking keys is in the audit trail. loadgen takes `--enrolment-key`. The Helm chart has `coordinator.deviceEnrolment`. `helm test` takes a key from a secret (`tests.enrolmentKeySecret`); without one it checks that registration is refused and says what it skipped. Migration 0007 adds a table and a column. See [ADR 0015](docs/adr/0015-enrolment-keys-for-device-registration.md).
  - **Changed default:** in production (`PULSEGRID_ENV=production`) registration now needs a key. Devices registered before keep working. Set `DEVICE_ENROLMENT=open` to keep registration open.
- **Phase 57, alert lifecycle:**
  - `POST /alerts` takes `expires_in_seconds`. `PATCH /alerts/{id}` changes the severity, title, message or expiry, and `POST /alerts/{id}/cancel` calls an alert off, with an optional reason. Both need the dispatcher role and are in the audit trail.
  - Connected devices get an update as the same alert with a higher `revision`, and a cancellation as an `alert_cancelled` message. A device that was away gets only what still applies: the newest revision, or the cancellation, and nothing that has expired.
  - `GET /alerts` and `GET /alerts/{id}` show each alert's status. The dashboard offers an expiry when sending, and lists recent alerts with their status and a Cancel button.
  - Migration 0006 only adds columns. An ordinary alert's JSON is unchanged ([ADR 0014](docs/adr/0014-alert-lifecycle-in-the-alert-stream.md)).
- **Fix: a replay that failed once was never tried again.** When the worker could not read a device's missed alerts, for example while a NATS cluster elected a new leader, it gave up without telling the device, which stayed connected without them. It now tries again until it succeeds or the device disconnects. Reading fewer stored alerts than the stream announced also counts as a failure. This is the likely reason the NATS failover test failed once in CI, whose logs did not keep the cause.
- **Phase 56, small fixes:**
  - A starting service waits for Postgres, Redis and NATS (`STARTUP_WAIT_SECS`, default 60 seconds in all) instead of exiting and being restarted with a growing back-off. Each try logs the cause. A refused login or an invalid URL still fails at once, and a stop request during the wait is honoured.
  - The nightly load run is centred on a shard border, so both workers get about half of the devices; before, one worker got all of them. The summary lists the devices per worker.
  - The README, the security policy and the testing page no longer say that sign-in and failover are missing, and count the tests correctly.
- **Fix found by the nightly load run:** a worker used about 170 KB of memory per idle device, because the WebSocket library allocates a 128 KiB read buffer for every connection. In a local rehearsal of the run, 3,000 devices filled the chart's 512 MiB limit. That is the likely reason the worker restarted in the middle of the run in CI, whose logs did not keep the cause. The worker now uses 4 KiB socket buffers. It also closes a connection whose message or frame is over 16 KiB; before, a device could make it buffer up to 64 MiB.
- **loadgen retries like a device:** a setup step refused in a temporary way (`429`, `502`, `503`, `504`, no worker for the shard yet, a refused or dropped connection) is tried again, up to four times with a growing pause. Before, one `503` on a busy machine counted the device as failed. Retried steps are counted in the result (`setup_retries`).
- **Nightly load run:** the run waits until the services have been ready, with no restart, for 30 seconds before it starts. It names any pod that restarted during the run, and keeps the logs and exit state of a crashed container. The default p99 limit is 3,000 ms instead of 1,500 ms, because identical rehearsals on shared CPUs ranged from 0.7 to 2.2 seconds.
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
