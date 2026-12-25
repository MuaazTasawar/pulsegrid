# Authentication & Security Model

[← Back to the README](../README.md) · [All docs](README.md)

How devices and operators are authenticated, and what is deliberately not covered.

## What exists today

| Control | Detail |
|---|---|
| **Device token** | Signed by the coordinator at registration, lifetime `DEVICE_TOKEN_TTL_HOURS` (default 30 days), `sub` = device UUID. A device with a valid token can get a new one (`POST /devices/token`), so a stolen token is ended by revoking the device, not by waiting. **HS256** with `JWT_SECRET` by default; **Ed25519** with a key pair if `JWT_PRIVATE_KEY_PATH` / `JWT_PUBLIC_KEY_PATH` are set. |
| **One-time WebSocket tickets** | A token is never put in a URL. The device trades it over HTTP for a ticket bound to that device, valid for 30 s and usable once; the worker consumes it atomically. A ticket for device A cannot open a socket as device B (`403`). |
| **Server-side location** | The worker takes the device's shard and position from the coordinator's Redis record, not from the client. A client cannot claim another shard to receive its alerts. |
| **Operator API keys** | `X-API-Key` on `POST /alerts`, `GET /alerts*`, `/admin/*` (coordinator and the worker's `/admin/presence`) and the dashboard's stream and device list. Each key belongs to a named operator and has a role, **viewer** (read), **dispatcher** (also send alerts) or **admin** (also revoke, delete and read the audit trail), and may have an expiry date ([configuration](configuration.md)). A role too low gets `403`; an expired key gets `401`, the same answer as an unknown key. Every key is compared in constant time and the comparison never stops early, so timing reveals neither whether a key matched nor which one. With no keys configured, every privileged call is refused. |
| **Dashboard sign-in (SSO)** | With `OIDC_ISSUER_URL` set, people sign in to the dashboard through the organisation's OpenID Connect provider (Keycloak, Entra ID, Okta, Google). The flow is authorization code with PKCE, a one-time state and a nonce. The ID token's signature (asymmetric algorithms only), issuer, audience, expiry and nonce are checked. The role comes from the person's groups (`OIDC_ROLE_MAP`); someone in no mapped group is not let in. The session is an `HttpOnly`, `SameSite=Lax` cookie (`Secure` and `__Host-` over https), kept in Redis only as a hash. A cookie request that changes something must carry `X-PulseGrid-CSRF: 1`. An admin can end every session at once (`POST /admin/sessions/revoke`). See [ADR 0012](adr/0012-dashboard-sign-in-with-openid-connect.md). |
| **Audit trail** | Alert dispatches, revocations and deletions are recorded with the operator's name and role, the target and the request id (`GET /admin/audit`), and the operator's name is on every log line of the request. Refused requests of known operators (expired key, role too low) are recorded as `access.denied`. |
| **Key expiry warnings** | At startup each service logs an error for every expired key and a warning for every key that expires within 14 days. The coordinator exports when each operator's last key runs out, and `OperatorKeyExpiringSoon` / `OperatorKeysExpired` fire from it; rotating a key does not set them off, because the newer key counts. |
| **Controlled registration** | With `DEVICE_ENROLMENT=key` (the default in production) a device registers only with an enrolment key that an admin made. Keys are stored as SHA-256 hashes and shown once; each can expire, be limited to a number of devices (held exactly, even when many register at once) and be revoked, with or without the devices that used it. A refusal does not say why the key failed. See [ADR 0015](adr/0015-enrolment-keys-for-device-registration.md). |
| **Revocation** | An operator can revoke a device: its token stops working at once, and a connected socket is told, then closed. The revocation is kept in Postgres as well as Redis, so it survives Redis losing its data. |
| **Rate limiting** | Per client IP, per-second token buckets with a burst allowance, on registration, location updates, alert dispatch and operator reads; a separate limit on WebSocket connects. The rate limiter is the outer layer on operator routes, so key guessing is throttled. |
| **Production mode** | `PULSEGRID_ENV=production` refuses to start with weak, short or placeholder secrets and operator keys. |
| **Shard ownership and leases** | A worker refuses (`421`) devices of shards it does not hold, and only one live worker can hold a shard. |
| **Dashboard hardening** | Strict Content-Security-Policy, `nosniff`, no framing, key kept in page memory only, server data rendered as text. |
| **Input validation** | Range checks, length limits, enum-typed severity. |
| **Error hygiene** | 5xx responses return a generic message; details go to logs only. |
| **Shared protocol code** | One implementation in `domain`, so issuer and verifier, and publisher and subscriber, cannot diverge. |

## What is not covered

These are real and worth knowing before any production use:

1. **TLS only with the production overlay.** Local defaults are plain `http://` and `ws://`. `docker-compose.prod.yml` puts Caddy in front of both services with automatic Let's Encrypt certificates and sets `WORKER_PUBLIC_URL` to a `wss://` address; see [`deploy/PRODUCTION.md`](../deploy/PRODUCTION.md). A deployment without that overlay must terminate TLS some other way.
2. **Operator keys are static secrets in the environment.** Each key has an operator name and every change is audited, but the names are only as trustworthy as whoever hands out the keys. For people, prefer dashboard sign-in (above), which names real accounts. A signed-in person keeps their role until the session ends, even if they are removed from a group at the provider in the meantime; `POST /admin/sessions/revoke` ends every session at once. Roles are coarse (three fixed levels, one per name), and an expiry is a date in the configuration, so adding, removing or changing a key needs a restart. Rotating a key means adding the new one under the same name, restarting, moving clients over, removing the old one and restarting again. Reads (`GET /alerts`, the dashboard) are not audited.
3. **An enrolment key is a shared secret.** It is built into or handed to every device of a batch, so whoever has one copy can register devices until the key is revoked, expires or runs out of places. Limit each key to the devices it is for, give it an expiry, and revoke it with `revoke_devices` if it leaks. With `DEVICE_ENROLMENT=open` registration is open to anyone who can reach the coordinator (rate limited only). Making, listing and revoking keys is done through the API; the dashboard has no page for it yet.
4. **HS256 is the default** and its secret is shared by whatever signs and verifies. Only the coordinator uses it today, but compromise of that secret allows forging tokens. Ed25519 is available.
5. **The dashboard shows real device positions** to anyone holding an operator key (capped at 500 per request), and loads Leaflet from cdnjs and tiles from OpenStreetMap.
6. **Behind a reverse proxy**, rate limiting sees the proxy's address unless `TRUST_PROXY_HEADERS=true` is set, and that must only be set when the proxy is trusted.
7. **Plain-text dev secrets.** `.env.example` ships placeholder secrets; production mode refuses them, dev mode does not.
