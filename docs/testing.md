# Testing

[← Back to the README](../README.md) · [All docs](README.md)

What is tested at which layer, how to run each kind of test, and what no automated test covers. The load tests and benchmark results are on [their own page](benchmarks.md).

- [Run the tests](#run-the-tests)
- [What each layer covers](#what-each-layer-covers)
- [The end-to-end harness](#the-end-to-end-harness)
- [Property tests and fuzzing](#property-tests-and-fuzzing)
- [Not covered](#not-covered)

## Run the tests

```powershell
cargo test --workspace --exclude integration-tests          # unit and property tests, no Docker
cargo test -p integration-tests                             # needs Docker: throwaway Postgres, Redis, NATS
cargo test -p integration-tests --test security_test        # one file
$env:PULSEGRID_TEST_LOG='1'; cargo test -p integration-tests --test replay_test -- --nocapture   # with service logs
```

If Docker is busy, a full integration run can fail while starting containers (the test panics at `start postgres testcontainer`). That is not a test failure: run the affected files one at a time with `--test <file>`.

## What each layer covers

| Layer | Where | What it covers |
|---|---|---|
| **Unit** | inside each crate (the coordinator has 76, the worker 50, `domain` 89, `infra` 29, `loadgen` 12) | Routing geometry, polygon checks, containment, cell tests and routing, language tags and the choice of a text, config validation, enrolment key shape, hashing and limits, rate limiting, request ids, replay cursor logic (batching, future and older acknowledgements), what a worker remembers as seen, connection registry and backpressure, control-message handling, the dashboard's content policy and limits, dispatch failure isolation and timing, shard pool expansion and assignment, pool and host-name configuration, load-test histograms surviving the trip between machines, merged percentiles equal to those of all samples, deliveries counted across machines |
| **Integration** | `tests/alert_dispatch_test.rs`, `tests/db_lifecycle_test.rs` (9 tests) | A real Postgres via `testcontainers`: the routing claim (a device's shard is among its alert's targets), circle queries including across the antimeridian, polygon queries giving the same devices as the workers' test for a grid of 324 over three shapes and agreement with the Rust geometry, retention purge and cascades, idempotent audit rows, and an older build starting against a newer schema (a rollback) |
| **Integration** | `tests/redis_nats_test.rs` (16 tests) | Real Redis and NATS with JetStream: exclusive, refreshable, expiring shard leases; single-use tickets; revocation; delivery counters; forward-only ack cursors; durable publish and replay since a timestamp, clock-skew handling, limits and shard isolation, missed alerts behind a minute with more messages than one fetch; control and telemetry messages |
| **End to end** | `tests/e2e_fanout_test.rs` (4 tests) | The real coordinator and worker: an alert reaches the device inside the circle and not one 6.7 km away in the same shard; delivery reports reach `/dashboard/stream`; `/dashboard/devices` lists the right devices; the page is served |
| **Client** | `clients/js/test/client.test.js` (15 tests, `npm test`) | The JavaScript client against a pretend server: when it acknowledges, a failing or hanging handler and a failing store, copies, updates, cancellations and expiry, reconnecting, a connection that died silently, when it gives up and when it does not, token renewal, positions sent late, its file store |
| **End to end** | `tests/org_test.rs` (3 tests) | Two organisations and an operator of the whole deployment: an alert, its counts and its cancellation stay within its organisation, live and by replay, and one for everyone reaches all; an organisation's admin can neither see nor change another's alerts, devices, enrolment keys, live deliveries or audit entries; people who sign in work in the organisation of their group, and someone with several is asked which one; an organisation's admin ends the sessions of that organisation and no others |
| **End to end** | `tests/client_test.rs` (2 tests, needs Node 22) | The JavaScript client as a program of its own: it gets every alert once, in its language, across a worker restart, a restart of the app and a move to another shard, hears of a cancellation it missed, and stops when revoked; a token is renewed with a valid token only, and not once the device is revoked; a `ping` is answered |
| **End to end** | `tests/language_test.rs` (2 tests) | Devices asking for a language, a variant of one, one without a translation, an invalid one and none each get the right text, live and by replay; new text without new translations is refused for a sent and for a scheduled alert; other changes keep the translations; they can be replaced and removed |
| **End to end** | `tests/schedule_test.rs` (4 tests) | A scheduled alert reaches no device before its time and arrives when it is due, with its send time as `created_at` and its expiry counted from it; it is recorded and replayed like any other; a time in the past or more than 30 days ahead is refused; changing it before it is due keeps revision 1 and moves its expiry with the send time; one cancelled before it is due is never sent and no device is told; once sent, its send time cannot change and an update is a new revision; two coordinators send each alert once; one due while NATS is down goes out when NATS is back |
| **End to end** | `tests/polygon_test.rs` (4 tests) | A polygon alert goes to the one shard the triangle reaches, not to the neighbours its circle reaches; it reaches the device inside and not one in the same shard beyond its long edge; Postgres counts the same devices; it is stored and delivered with its polygon; devices that connect later get it by replay only inside; `/dashboard/devices?polygon=` lists the device inside only; bad polygons, and a polygon sent with a circle, are refused and nothing is stored; one alert with two shapes, one of them across longitude 180, reaches the devices in both and on both sides of the line, not those between, and an update made from the stored alert does too |
| **End to end** | `tests/replay_test.rs` (4 tests) | Acknowledge A, close cleanly (the worker answers the close handshake), miss B, reconnect and get exactly B; a new device is sent the recent alerts of its area; and not alerts for other places; with NATS frozen while a device connects, the replay is tried again and arrives on the same connection |
| **End to end** | `tests/lifecycle_test.rs` (4 tests) | An update reaches the devices inside the circle and a cancellation the whole shard; a cancelled or expired alert cannot be updated (409); cancelling twice repeats the first cancellation; a device that was away gets the newest revision or the cancellation, once; expired alerts are not replayed; the area cannot be changed |
| **End to end** | `tests/enrolment_test.rs` (5 tests) | With `DEVICE_ENROLMENT=key`: no key, a malformed one and an unknown one are refused with 401 and counted by reason; a device registers with an admin's key and gets alerts; the key is in the answer that made it and in no listing; twenty devices registering at once on a five-device key get exactly five places; an expired key and a revoked one are refused, and revoking twice keeps the first time; revoking a key with its devices closes their sockets and blocks their tickets, but not a device of another key; with registration open a key that is sent is still checked and counted; bad key requests are refused; making and revoking keys is in the audit trail |
| **End to end** | `tests/audit_test.rs` (3 tests) | Two operators dispatch, revoke and delete: each action is recorded with the right operator, target, outcome and request id, newest first; filters and paging work; unknown keys and failed calls leave no entry; a viewer refused with 403 and an expired key refused with 401 are recorded as `access.denied` with their role; the trail needs a key and rejects bad filters |
| **End to end** | `tests/security_test.rs` (6 tests) | Every operator endpoint (including both dashboard ones and the audit trail) refuses a missing or wrong key (enrolment key routes included); each route against each role (403 below its role, let through at or above it) and an expired key (401 everywhere); device endpoints refuse missing or forged tokens; a ticket works once and only for its own device; revoking a device tells it, closes its socket and blocks new tickets |
| **End to end** | `tests/pool_test.rs` (2 tests) | Two workers of a pool split 32 shards between them, each held once; a device whose shard moves is told `shard_moved` and reconnects to the new holder; when the holder leaves, the other member takes every shard at once and the device gets an alert there; a member refuses devices of shards it does not hold with 421 |
| **End to end** | `tests/sso_test.rs` (4 tests) | Against a mock OpenID Connect provider: a person signs in, gets the highest role of their groups, sends an alert only with the CSRF header, is refused admin routes, and appears in the audit trail as `sso:<name>` with sign-in and sign-out; a key beats a cookie; sign-out ends the session; an admin ends every session at once; ID tokens with a wrong nonce, audience or issuer, expired, signed with another key, unsigned or HMAC-signed are all refused, a callback works once and a reused one never reaches the provider, one started in another browser is refused while two tabs of one browser both work, someone in no mapped group gets 403, and a forged cookie is refused; without settings the routes say so |
| **End to end** | `tests/sso_keycloak_test.rs` (1 test) | Against a real Keycloak (realm imported from `tests/fixtures/oidc`): the login form, PKCE, Keycloak's RS256 ID token, the role from group membership, Keycloak's sign-out page, and a user in no group refused |
| **End to end** | `tests/ha_test.rs` (3 tests) | Failover with one node killed under a running system: the server leading the alert stream in a three-server NATS cluster (alerts flow again, and a new device is replayed alerts stored before and after); the Redis master behind Sentinel (tickets come back once the replica is promoted, and the device's record survived); the Postgres primary, with its address first moved to the unpromoted replica (writes refused with 503, not 500) and then promoted (registration works again, and the replicated device is there). No process is restarted |
| **End to end** | `tests/loadgen_test.rs` (3 tests) | Two load agents in process register their devices with an enrolment key, prepare them, start together and their merged result adds up: every alert of either agent reached all devices of both, and each agent's latency samples are exactly its own alerts on its own devices; an agent refuses a wrong or missing token, refuses to start or report before a run, refuses a meaningless run, runs one thing at a time and resets a prepared run. With `--reconnect`, the worker is replaced while alerts are sent: every device comes back and none misses an alert |
| **End to end** | `tests/resilience_test.rs` (2 tests) | The worker stops and a new one starts on another port: an alert sent in between is replayed; with no worker a device is told there is no address, and gets one again when a worker returns |
| **End to end** | `tests/outage_test.rs` (8 tests) | Postgres, Redis and NATS are each stopped and started again at the same address: requests fail fast with the right status, `/ready` names the dependency, what does not need it keeps working (live delivery without Redis, open sockets without Postgres or NATS), and everything recovers without a restart; a revoked device stays revoked after Redis is flushed. Both services started while all three are stopped wait for them and then work; a refused Redis or Postgres login at startup fails at once. The alert stream is made again after NATS loses it. A worker cut off from NATS sends its connected devices each alert they missed, once and in order |
| **Property** | `crates/domain/tests/properties.rs` (24), `crates/fanout-worker/tests/properties.rs` (3) | Rules checked against hundreds of random inputs each, with failures shrunk to a minimal example: a device anywhere inside an alert circle is in one of the alert's shards; a bigger radius never targets fewer shards; the SQL pre-filter boxes cover the whole circle, across the antimeridian and near the poles; routing never panics; a polygon across longitude 180 holds the same points as the same one at longitude 0; a device in any shape of an area is in one of its shards and in the circle around it; distance is symmetric and obeys the triangle inequality; control frames and acknowledgements survive JSON unchanged; each operator key identifies its own operator and nothing else, and a role and expiry written into an entry come back unchanged; tokens verify only with their secret; acknowledgement batching never loses the newest value; replay sends exactly the newest matching alerts in order; every shard of a pool goes to exactly one member, whatever the order of the member list, and a leaving member only moves its own shards |
| **Fuzzing** | `fuzz/fuzz_targets/` (6 targets) | libFuzzer feeds generated input to everything that parses outside data: a device's text frames, alert and cancellation payloads from NATS, control messages, coordinates and radii, the operator key list, device tokens (HS256 and Ed25519). Each must refuse bad input without panicking, and the alert target also checks that a delivered alert only reaches sockets inside its circle |
| **Monitoring contract** | `tests/metrics_contract_test.rs` (4 tests, no Docker) | Every PulseGrid metric used by an alert rule or a Grafana panel is really exported by the services; every alert rule has a promtool test; the dashboard is valid JSON and uses the provisioned datasource |
| **Alert rules** | `deploy/prometheus/alerts_test.yml` (run by `promtool` in CI) | Each rule fires on made-up data when it should, with the expected labels and message, and stays quiet when it should not |
| **Helm chart** | CI job *Helm chart in kind* ([details](kubernetes.md#how-ci-tests-the-chart)) | Lint; bad values refused for the right reason; a real install in kind; `helm test`; `scripts/smoke.ps1` through port-forwards; a worker restart that hands its shards over |
| **Load** | Workflow *Nightly load run* ([details](benchmarks.md#nightly-load-run)) | Every night, three load agents in a three-node kind cluster drive the chart's services. Every device must connect, at least 99.9% of the expected deliveries must arrive, and p99 must stay under a limit. The merged result is kept and compared with the night before. Then a worker, Redis and NATS are killed in turn, and no accepted alert may be missing on any device ([details](benchmarks.md#failures-under-load)) |
| **Manual / live** | `scripts/smoke.ps1`, `scripts/replay-smoke.ps1`, the dashboard | The same paths against live processes |

**93 integration and end-to-end tests** in total.

## The end-to-end harness

The end-to-end tests share a harness (`tests/common/mod.rs`): `Stack::start()` starts a fresh Postgres, Redis and NATS (JetStream) with `testcontainers`, then the real coordinator and worker in the test process on random ports, and gives the test helpers for registering devices, getting tickets, opening sockets, sending alerts and reading Server-Sent Events. Each test gets its own world, so tests cannot interfere; at most two stacks run at the same time so that a laptop is not asked to start fifteen containers at once.

The coordinator and the worker can run inside a test because both are libraries with a thin `main` ([ADR 0007](adr/0007-pure-domain-crate-and-services-as-libraries.md)).

## Property tests and fuzzing

Property tests are ordinary tests and run with the unit tests. When one fails, proptest shrinks the input to a small example and saves it in a `*.proptest-regressions` file next to the test; that file is committed, so the case is tried first on every later run.

They found one real inexactness while they were being written: `serde_json` did not turn every `f64` back into the same number (for example `51.721819381637836` came back as `51.72181938163784`), so a position sent from the coordinator to a worker could move by a few nanometres. The workspace now enables `serde_json`'s `float_roundtrip` feature, and the test keeps it that way.

Run more cases, or fuzz locally (fuzzing needs a nightly toolchain; the `fuzz` crate is outside the workspace):

```powershell
$env:PROPTEST_CASES='5000'; cargo test -p domain --test properties     # more random cases
cargo install cargo-fuzz                                                  # once
cargo +nightly-2026-09-01 fuzz list
cargo +nightly-2026-09-01 fuzz run routing fuzz/corpus/routing fuzz/seeds/routing -- -max_total_time=300
```

On Windows the fuzz binaries need the AddressSanitizer runtime from Visual Studio on `PATH` first, otherwise they exit at once with `0xc0000135` (a missing DLL), which is not a crash:

```powershell
$env:PATH = "$(Split-Path (Get-ChildItem 'C:\Program Files\Microsoft Visual Studio' -Recurse -Filter clang_rt.asan_dynamic-x86_64.dll | Where-Object FullName -like '*HostX64\x64*' | Select-Object -First 1).FullName);$env:PATH"
```

`routing` runs far fewer inputs per second than the other targets: a large radius near a pole expands into tens of thousands of cells per call. That is the bounded worst case of the algorithm ([Complexity](routing.md#complexity)), not a hang.

CI fuzzes every target for one minute on each push ([CI](ci-and-containers.md#github-actions)). A crash leaves the input in `fuzz/artifacts/<target>/`; `cargo fuzz run <target> <file>` replays it.

## Not covered

Real mobile networks and devices, TLS, multi-host deployment, outages much longer than a few seconds, and NATS losing its stored stream.
