# 0002. One NATS subject per shard, stored in JetStream for replay

[← All decisions](README.md)

**Status:** Accepted

## Context

The coordinator must hand an alert to the workers that hold the targeted shards, quickly, without knowing which worker that is. Devices also go offline (tunnels, flat batteries, a worker restart) and must not simply lose the alerts sent meanwhile.

## Decision

- The coordinator publishes each alert once per targeted shard, to `alerts.geo.<prefix>`. Cost is proportional to the number of shards, not of devices.
- The publish is **durable**: the JetStream stream `ALERTS` captures `alerts.geo.>` with file storage and keeps it for `ALERT_STREAM_MAX_AGE_SECS`.
- Workers receive live alerts through a **plain subscription** to their shards' subjects, at core NATS speed.
- On connect, the worker **replays** from the stream: the alerts after the device's acknowledgement cursor whose circle contains the device. The cursor is the `created_at` of the newest acknowledged alert, kept in Redis, and only moves forward. Replay reads from 60 s before the cursor and cuts exactly on `created_at`, so clock differences between the coordinator and the NATS server do not skip an alert.

## Consequences

- One publish serves both live delivery and later replay.
- A worker restart or a device reconnect does not lose alerts that are still in the stream; the tests cover both.
- JetStream storage is one more thing to run and back up, and in the provided Compose files it is a single server, so it is also a single point of failure for durability.
- There is no exactly-once guarantee. An acknowledged alert is not replayed, but a cursor that could not be written can mean a repeat.

## Alternatives

- **Core NATS only:** simplest and fastest, but an offline device would miss alerts for good.
- **Postgres as the replay source:** the alerts are already stored there, but replay would then put read load on the database on every reconnect, and the worker would need database access it does not otherwise have.
- **A consumer per device:** precise delivery tracking, but thousands of server-side consumers for one stream.
