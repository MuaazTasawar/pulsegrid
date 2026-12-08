# 0004. One-time WebSocket tickets, and the worker trusts the coordinator's record

[← All decisions](README.md)

**Status:** Accepted

## Context

Browsers and many WebSocket clients cannot set an `Authorization` header on the upgrade request, so credentials often end up in the URL, and URLs end up in access logs, proxies and browser history. A device token lives for 30 days, so a leaked one is valuable. Separately, the worker must decide which shard a connecting device belongs to; if it believed the client, a client could claim any shard and receive other areas' alerts.

## Decision

- A device trades its token over HTTP (`POST /devices/ws-ticket`) for a **ticket**: bound to that device, valid for 30 seconds, usable once. The worker consumes it atomically in Redis. The ticket response also names the worker to connect to.
- The worker takes the device's **shard and position from the coordinator's record in Redis**, never from the client. A stale shard hint from the client is answered with `421`.

## Consequences

- A token never appears in a URL. A leaked ticket is useless after one use or 30 seconds.
- A client cannot listen to another shard.
- Every connect costs one extra HTTP round trip.
- The worker depends on Redis at connect time: if Redis is down, new connections are refused with `503` (open sockets are unaffected).

## Alternatives

- **The token in the URL:** no extra request, but long-lived credentials in logs.
- **The token in the first WebSocket message:** no extra request either, but the worker must accept unauthenticated sockets and hold them until the message arrives.
- **`Sec-WebSocket-Protocol` as a carrier:** works in browsers, but it is a misuse of the header and still logged by some proxies.
