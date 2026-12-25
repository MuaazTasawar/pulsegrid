# 0020. A device client library, token renewal and ping

[← All decisions](README.md)

**Status:** Accepted

## Context

Everything a device has to do right was written down in the API reference and left to each app: ask for a ticket every time, wait with acknowledgements until the replay is complete, ignore older revisions, follow its shard to another worker, spread out reconnects. Getting one of these wrong loses warnings without any error to notice. Writing a client also showed two things that no app could get right:

- **A device token could not be renewed.** After `DEVICE_TOKEN_TTL_HOURS` (30 days) the device was refused and had to register again, which takes another place of its enrolment key, or needs a key the app no longer has.
- **An app could not tell a dead connection from a quiet one.** The worker's WebSocket pings are answered by the browser or runtime, and the app never sees them. After a change of network, a phone can hold a connection that leads nowhere for many minutes.

## Decision

- **A client in JavaScript** (`clients/js`), without dependencies and with TypeScript types. It runs in Node 22+, and is written for browsers and React Native too, using only `fetch`, `WebSocket` and `TextDecoder`.
- **An alert is acknowledged after the app's handler has finished and the state is saved**, in that order. If either fails, nothing more is acknowledged on that connection, later alerts are still handed over, and a new connection fetches the failed one again after 30 seconds, then at growing intervals up to 10 minutes.
- **The client remembers what it was given** (in a store the app chooses), so an alert reaches the handler once per revision even though the server may send it several times.
- **It gives up only on PulseGrid's own word**: a `401` or `404` with the API's error body, or a `revoked` message. The same status from a proxy or a login page is a reason to try again.
- **`POST /devices/token`** gives a device with a valid token a new one. The client asks when half the lifetime is over. The old token stays valid until it expires, so a lost answer does no harm.
- **`{"type":"ping"}`** from a device is answered with `{"type":"pong"}`. The client asks every 30 seconds and reconnects after 75 seconds of silence, but only if this worker has answered a ping before.

## Consequences

- A stolen token can now be renewed for as long as the device exists, where it used to end after 30 days. Revoking the device ends it, the old token and any renewed one. Installations that want the old limit can block the route at their proxy.
- The integration tests need Node 22 to run the client against the real services.
- The client works with coordinators and workers of the version before: without `token_expires_in_secs` it does not renew, and without a `pong` it does not judge a silent connection.
- The API does not allow cross-origin requests, so a page in a browser must be served from the coordinator's own origin or through a proxy on the page's. Apps and Node programs are not affected.

## Alternatives

- **A client in Rust**: would share types with the server and need no second toolchain in the tests, but the devices that get warnings are mostly phones, and few apps can use a Rust library without a binding.
- **Tokens that never expire**: no renewal needed, but a token leaked from a backup would work for good, also for a device long gone.
- **Renewing the token with every ticket**: no new route, but it writes the device's storage at each connection, for a change needed every two weeks.
- **A client that reconnects every few minutes to be safe**: needs no ping, but costs every device a ticket and a replay each time.
