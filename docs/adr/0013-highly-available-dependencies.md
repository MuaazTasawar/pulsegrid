# 0013. Highly available dependencies, configured through the URLs the services already have

[← All decisions](README.md)

**Status:** Accepted

## Context

The services survived a dependency going away and coming back ([outage tests](../testing.md)), but each dependency was one server. While it was down, alerts were stored nowhere (NATS), devices could not get tickets (Redis), or nothing could be dispatched (Postgres). Losing the NATS server's disk lost every stored alert. Each dependency can run as a replicated group with automatic failover, but the services have to find the current leader and must not keep using a server that is no longer it.

## Decision

- **NATS:** `NATS_URL` may list several servers. The client connects to one and moves to another when it is lost. `NATS_STREAM_REPLICAS` (1 to 5) is the number of servers that keep the alert stream, so an acknowledged alert survives the loss of a minority of them. Both services set up the stream with the same value.
- **Redis:** `REDIS_URL=redis+sentinel://host:port,.../<master>[/<db>]` asks Sentinel for the current master each time a connection is made. The services use the same `infra::redis::Pool` either way, so no store changed. A connection that fails with a lost-connection, `READONLY`, `LOADING` or `MASTERDOWN` error is closed rather than returned to the pool. Otherwise a pool could keep talking to an old master that has come back as a replica, and every write would fail until it was recycled.
- **Postgres:** no client-side discovery. `DATABASE_URL` points at an address that always leads to the primary, maintained by the failover manager (Patroni with HAProxy, CloudNativePG, a managed writer endpoint). The pool does three things:
  - It refuses new connections to a read-only server.
  - On a lost connection or a refused write (SQLSTATE `25006`, `57P0x`, `08xxx`), it marks every connection made before that moment as stale, and stale connections are dropped when next taken out.
  - It reports these failures as `503`, which callers may retry.
- Each failover is tested end to end with one node killed under a running system (`tests/ha_test.rs`).

## Consequences

- Losing a single server of any dependency is survived without restarting the services. Requests that need the failed dependency answer `503` for the few seconds the failover takes.
- No new settings were needed for Redis or Postgres. Secrets in `_FILE` form keep working.
- The Postgres staleness mark is per process, so a failover sign from one pool makes others in the same process reconnect too. That costs a reconnect, nothing more.
- Redis and Postgres replication are asynchronous by default, so a failover can lose the last writes the old leader had not copied. For Redis that is acceptable: its data is short-lived or rebuilt. For Postgres it is the operator's choice of synchronous replication.
- `docker-compose.ha.yml` shows NATS and Redis set up this way. The Helm chart does not run the dependencies, so their operators are chosen by whoever runs the cluster.

## Alternatives

- **Redis Cluster** instead of Sentinel: shards the data, which PulseGrid does not need. Its scripts and multi-key operations are limited to one hash slot, and several of the stores use more than one key.
- **Multi-host `DATABASE_URL` with `target_session_attrs=read-write`:** libpq supports it, but the Rust driver used here does not. A failover address works with every Postgres setup and keeps the services unaware of the topology.
- **A connection check before every query (`pg_is_in_recovery()`):** catches a demoted primary sooner, at the cost of a round trip per request. The read-only error already tells us, on the first write.
