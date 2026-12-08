# 0005. Shard ownership through leases in Redis

[← All decisions](README.md)

**Status:** Accepted

## Context

Each shard must be served by exactly one worker: two workers on the same shard would deliver every alert twice, and none would leave the devices without a place to connect. Workers are deployed, crash and move to other ports, and the coordinator must know where to send devices.

## Decision

- A worker **leases** each of its shards in Redis at startup (`shard-worker:<prefix>`, value = its public WebSocket URL) with a TTL (`SHARD_LEASE_TTL_SECS`, default 30 s), renews the lease every third of the TTL, and releases it on a clean shutdown.
- A worker refuses to start if one of its shards is already leased by another live worker.
- The coordinator reads the lease to put the right `ws_url` into each ticket, or `null` if no worker holds the shard.

## Consequences

- Ownership is disjoint, and a clean deploy hands a shard over at once, even to a worker on a new port.
- A crashed worker's lease lapses by itself after the TTL. Until then, tickets still name the dead worker, and devices must retry.
- If Redis loses its data, workers re-claim their leases on the next renewal.
- Shards are assigned by configuration (`FANOUT_WORKER_SHARD_PREFIXES`), not rebalanced automatically.

## Alternatives

- **A static map in configuration:** simple, but nothing prevents two workers from claiming the same shard, and the coordinator would need redeploying whenever a worker moves.
- **A consensus service (etcd, Consul):** stronger guarantees, but one more system to run, for a problem a TTL key solves well enough.
