# 0011. Worker pools: shards shared out by rendezvous hashing over a member list in Redis

[← All decisions](README.md)

**Status:** Accepted

## Context

With [shard leases](0005-shard-leases-in-redis.md) each worker is given a fixed list of shards (`FANOUT_WORKER_SHARD_PREFIXES`). Adding capacity means splitting the lists by hand and restarting workers, and a worker cannot be scaled by an autoscaler: a second copy with the same list is refused its leases. What is wanted is a set of identical workers that can be scaled up and down, by hand or by connection count, with the shards following on their own.

## Decision

A worker can be a member of a **pool** instead (`FANOUT_WORKER_SHARD_POOL`, `FANOUT_WORKER_POOL_NAME`):

- **Membership** is a sorted set in Redis, `worker-pool:<name>:members`. Each member is a worker's public URL, scored by when its membership runs out. A member renews it three times per lease TTL; the script that renews it also drops expired members and returns the list, using the Redis server's clock, so the workers' clocks never matter. A stopping worker removes itself.
- **Assignment** is rendezvous (highest random weight) hashing: shard `s` belongs to the member `m` with the highest `score(m, s)`, a fixed 64-bit hash. Every member computes it from the same list, so they agree without talking to each other. When a member joins, the only shards that move are those that move to it; when one leaves, only its own shards move.
- **Leases still decide.** A member claims a shard assigned to it only through the existing lease, and lets go of a shard that is no longer its own before anyone else can claim it. While two members' views of the list differ for a moment, the lease keeps a shard with one worker; the newcomer waits (and is not ready) until it is handed over.
- **Handing over** a shard: new connections are refused (421, naming the holder), the subscription stops, connected devices get `{"type":"shard_moved"}` and are closed, the lease is released, and a message on `pool.<name>.changed` makes the other members run a round at once instead of at their next tick. The devices ask for a new ticket, are sent to the new holder, and get what they missed through the usual replay.
- **Kubernetes:** a pool is a StatefulSet. Its pods' stable names are put into `WORKER_PUBLIC_URL` (`{hostname}`), so a restarted pod has the same name in the pool and takes back the same shards. KEDA can scale it on `pulsegrid_worker_pool_connections`.

Fixed shard lists stay as they were; a deployment can mix groups and pools as long as no shard is in both.

## Consequences

- A pool can be scaled with one command, or by KEDA, and a pod's failure moves only its shards, to the remaining members.
- Every scale step disconnects the devices of the shards that move. They reconnect within seconds and lose no alert (replay), but scaling often is not free; the chart's KEDA settings scale down slowly and one pod at a time.
- Between a shard's release and its claim by the new holder there is a short gap (one Redis round trip after the nudge, or one tick if the nudge is lost) in which alerts for it are delivered only by replay.
- Each worker needs an address of its own that devices can reach. In a cluster that is a pod's DNS name; from outside it is one ingress host per possible pod (the chart renders them up to `maxReplicas`) or another way to route to single pods.
- The hash must never change: workers of different versions in one pool must compute the same assignment. A unit test pins one score.
- A pool is limited to 1024 shards, since each held shard is one NATS subscription.

## Alternatives

- **A coordinator that assigns shards** (a leader elected through Redis that writes an assignment table): one place that sees everything and could balance by load, but a leader election, a table to keep in step and a single point that must be up for anything to move. Rendezvous hashing needs none of that.
- **Consistent hashing on a ring**: also moves few shards, but needs virtual nodes to spread evenly; rendezvous hashing spreads evenly with no tuning and the pools are small enough (at most 1024 shards × a few dozen members) for its cost to be irrelevant.
- **Workers grabbing any free shard up to a quota**: simple, but the result depends on timing, a restarted pod gets different shards, and nothing moves shards back to a new member without extra rules.
- **One Deployment per shard group, scaled by adding groups** (what the chart did before): still supported, and simpler to reason about, but not something an autoscaler can do.
