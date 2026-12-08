# 0006. Persist first, publish shards independently, report partial failure with 207

[← All decisions](README.md)

**Status:** Accepted

## Context

One alert is published to several shards. Any one publish can fail or hang (NATS unreachable, a slow server acknowledgement). An emergency operator needs to know quickly what went out and what did not, and there must be a record of every alert that was attempted.

## Decision

- The alert is **saved in Postgres before** anything is published. If Postgres is down, nothing is sent and the request fails with a 5xx.
- Every shard is published **in parallel and independently**, each durable publish bounded by a **3-second timeout**.
- If some shards fail, the API answers **`207 Multi-Status`** and lists them in `failed_shards`; the other shards are still delivered.

## Consequences

- Partial delivery is visible and can be retried for just the failed shards, instead of a blanket `500`.
- An outage costs one timeout for the whole request, not one per shard.
- Every attempt leaves a record, so an alert row can exist with no delivery rows.
- Callers must handle `207`.
- A transient slowdown above 3 seconds counts as a failure.

## Alternatives

- **All or nothing:** easier for callers, but one bad shard would block an alert for everyone else.
- **Publish first, save afterwards:** a faster first delivery, but an alert could reach devices with no record of it.
