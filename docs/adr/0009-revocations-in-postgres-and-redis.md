# 0009. Revocations are kept in Postgres as well as Redis

[← All decisions](README.md)

**Status:** Accepted

## Context

Device tokens are stateless and live for 30 days, so revoking a device needs a list that every request checks. Checking Redis is fast, but Redis is configured as a cache: if it restarts without persistence or is flushed, the list is gone and every revoked token works again.

## Decision

- A revocation is written to **Postgres** first (the durable record, which also checks that the device exists) and then to **Redis** (the fast list).
- Every device request checks the Redis list. If Redis is unavailable, the request is refused with `503` (**fail closed**), because the list cannot be checked.
- The requests that matter also read the device from Postgres, which skips revoked devices: above all the WebSocket ticket. So if Redis has forgotten a revocation, the device still cannot get a ticket, and without a ticket it cannot open a socket.

## Consequences

- A revocation survives Redis losing its data; the outage tests flush Redis and check exactly that.
- Device requests depend on Redis being up. Alert dispatch and live delivery do not.
- Revoking a device needs both stores to be writable.

## Alternatives

- **Redis only:** simpler, but a Redis flush silently un-revokes devices.
- **Postgres only:** durable, but a database query on every authenticated request, including the cheap ones.
- **Short-lived tokens with refresh:** revocation would take effect when the token expires; that is a larger protocol change for devices.
