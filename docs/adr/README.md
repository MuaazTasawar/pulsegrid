# Architecture decision records

[← Back to the README](../../README.md) · [All docs](../README.md)

Each record explains one decision that shapes the system: the problem, what was decided, what it costs, and what else could have been done. A record is not edited when the decision changes; a new record replaces it and the old one is marked **Superseded**.

| # | Decision | Status |
|---|---|---|
| [0001](0001-geohash-prefix-as-shard-key.md) | A 4-character geohash prefix is the shard key | Accepted |
| [0002](0002-nats-subject-per-shard-with-jetstream-replay.md) | One NATS subject per shard, stored in JetStream for replay | Accepted |
| [0003](0003-bounded-queues-drop-on-backpressure.md) | Bounded per-connection queues that drop instead of waiting | Accepted |
| [0004](0004-one-time-websocket-tickets.md) | One-time WebSocket tickets, and the worker trusts the coordinator's record | Accepted |
| [0005](0005-shard-leases-in-redis.md) | Shard ownership through leases in Redis | Accepted |
| [0006](0006-partial-dispatch-with-207.md) | Persist first, publish shards independently, report partial failure with 207 | Accepted |
| [0007](0007-pure-domain-crate-and-services-as-libraries.md) | A pure `domain` crate, and services built as libraries | Accepted |
| [0008](0008-named-operator-keys-and-audit-trail.md) | Named operator keys and an audit trail of privileged actions | Accepted |
| [0009](0009-revocations-in-postgres-and-redis.md) | Revocations are kept in Postgres as well as Redis | Accepted |
| [0010](0010-operator-roles-and-key-expiry.md) | Three fixed operator roles and key expiry, in the key list | Accepted |
| [0011](0011-worker-pools-with-rendezvous-hashing.md) | Worker pools: shards shared out by rendezvous hashing over a member list in Redis | Accepted |
| [0012](0012-dashboard-sign-in-with-openid-connect.md) | Dashboard sign-in through an OpenID Connect provider, with roles from its groups | Accepted |
| [0013](0013-highly-available-dependencies.md) | Highly available NATS, Redis and Postgres, configured through the URLs the services already have | Accepted |
| [0014](0014-alert-lifecycle-in-the-alert-stream.md) | Updates and cancellations of an alert travel the same way as alerts | Accepted |
| [0015](0015-enrolment-keys-for-device-registration.md) | Devices register with an enrolment key that an admin made | Accepted |
| [0016](0016-polygon-alert-areas.md) | Polygon alert areas, straight on the map, routed through a circle around them | Accepted |
| [0017](0017-scheduled-alerts.md) | Scheduled alerts kept in Postgres and claimed by any coordinator with `SKIP LOCKED` | Accepted |
| [0018](0018-alerts-in-several-languages.md) | Alerts carry their translations; the worker sends each device the text in its language | Accepted |
| [0019](0019-areas-of-several-shapes-and-longitude-180.md) | An area can be several polygons and cross longitude 180 | Accepted; extends 0016 |
| [0020](0020-a-device-client-library.md) | A JavaScript client library for devices, with token renewal and an app-level ping | Accepted |
| [0021](0021-several-organisations.md) | Several organisations on one deployment, separated by operator key, enrolment key and alert | Accepted |

To add one, copy the shape of an existing record (Context, Decision, Consequences, Alternatives), give it the next number, and add it to this table.

## Smaller decisions

Choices that matter but do not need a full record.

| Decision | Rationale | Trade-off |
|---|---|---|
| **Dashboard over Server-Sent Events read with `fetch`** | Works with the `X-API-Key` header, which `EventSource` cannot send; no WebSocket needed for one-way data | Hand-written SSE parsing in the page |
| **Strict CSP on the dashboard, static assets embedded in the binary** | The page handles an operator key; one binary to deploy | Leaflet and tiles still come from third parties |
| **One isolated stack per end-to-end test** | Tests cannot interfere with each other | Slower; at most two stacks run at once |
| **Pinned Rust toolchain** | Reproducible builds and no surprise lints in CI | Upgrades are manual |
| **Hand-rolled Prometheus metrics** | Fewer dependencies | Minimal metrics until expanded |
| **Worker groups in the Helm chart: one pod each, `Recreate`** | A shard is held by one worker through a lease, so a group cannot have replicas, and the old pod must release its leases before the new one starts | A group restart disconnects its devices for a few seconds; capacity grows by splitting shards over more groups, or with a [pool](0011-worker-pools-with-rendezvous-hashing.md) |
| **Exact `f64` JSON round trip (`serde_json` `float_roundtrip`)** | A position sent between processes arrives unchanged; a property test found the difference | Slightly slower float parsing |
