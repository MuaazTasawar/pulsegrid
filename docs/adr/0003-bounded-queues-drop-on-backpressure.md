# 0003. Bounded per-connection queues that drop instead of waiting

[← All decisions](README.md)

**Status:** Accepted

## Context

A worker fans one alert out to every socket in a shard. Some of those sockets are slow: a phone on a bad network, or a client that stopped reading. If the fan-out loop waits for a slow socket, every device behind it in the shard waits too.

## Decision

Each connection has a **bounded queue** with its own writer task. The fan-out loop uses `try_send`: if a device's queue is full, the alert is **dropped for that device only** and counted as `dropped` in the delivery telemetry.

## Consequences

- One slow client can never stall delivery to the others; the fan-out time per shard stays in the sub-millisecond range in the benchmarks.
- Live delivery is lossy under backpressure, on purpose. Replay ([0002](0002-nats-subject-per-shard-with-jetstream-replay.md)) gives a device that reconnects what it missed, as long as the alert is still in the stream.
- Drops are visible per shard and per alert on the dashboard and in the logs, so a backlog is noticed rather than hidden.

## Alternatives

- **Unbounded queues:** nothing is dropped, but one stalled client can make the worker run out of memory.
- **Awaiting each send:** nothing is dropped, but one slow client delays everyone in its shard.
