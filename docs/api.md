# API Reference

[← Back to the README](../README.md) · [All docs](README.md)

Every HTTP and WebSocket endpoint of the coordinator and the worker.

- [POST /devices/register](#post-devicesregister)
- [POST /devices/token](#post-devicestoken)
- [POST /devices/ws-ticket](#post-devicesws-ticket)
- [PUT /devices/location](#put-deviceslocation)
- [DELETE /devices/me](#delete-devicesme)
- [POST /alerts](#post-alerts)
- [PATCH /alerts/{id}](#patch-alertsid)
- [POST /alerts/{id}/cancel](#post-alertsidcancel)
- [GET /alerts and GET /alerts/{id}](#get-alerts-and-get-alertsid)
- [Admin endpoints](#admin-endpoints)
- [Dashboard endpoints](#dashboard-endpoints)
- [GET /connect/{device_id}?ticket=<ticket> (WebSocket, worker)](#get-connectdevice_idticketticket-websocket-worker)
- [Operational endpoints (both binaries)](#operational-endpoints-both-binaries)
- [GET /admin/presence/{device_id} (worker)](#get-adminpresencedevice_id-worker)

Base URLs (defaults): coordinator `http://localhost:8090`, worker `http://localhost:8081`.
All JSON errors from the coordinator have the shape `{"error": "<message>"}`. "Operator" means the `X-API-Key` header must hold one of `OPERATOR_API_KEYS` that has not expired, with at least the role named in brackets (viewer < dispatcher < admin; a key without a role is an admin); "device" means `Authorization: Bearer <token>`. A missing, unknown or expired key gets `401`; a valid key whose role is too low gets `403`.

| Method and path | Auth | Purpose |
|---|---|---|
| `POST /devices/register` | enrolment key when `DEVICE_ENROLMENT=key` (rate limited) | Register a device, get a token |
| `POST /devices/token` | device | Gives the device a new token before the old one expires |
| `POST /devices/ws-ticket` | device | Get a one-time WebSocket ticket and the worker's URL |
| `PUT /devices/location` | device | Update the device's position |
| `DELETE /devices/me` | device | Deregister the device |
| `POST /alerts` | operator (dispatcher) | Dispatch an alert |
| `PATCH /alerts/{id}` | operator (dispatcher) | Change an alert and send the new revision |
| `POST /alerts/{id}/cancel` | operator (dispatcher) | Call an alert off and tell the devices |
| `GET /alerts`, `GET /alerts/{id}` | operator (viewer) | Recent alerts; one alert with its delivery details |
| `POST /admin/devices/{id}/revoke` | operator (admin) | Block a device and close its socket |
| `DELETE /admin/devices/{id}` | operator (admin) | Deregister any device |
| `GET /admin/audit` | operator (admin) | Who did what: the audit trail of privileged actions |
| `POST /admin/enrolment-keys`, `GET /admin/enrolment-keys` | operator (admin) | Make an enrolment key; list them |
| `POST /admin/enrolment-keys/{id}/revoke` | operator (admin) | Stop a key, and optionally the devices that used it |
| `GET /dashboard`, `/dashboard/app.js`, `/dashboard/app.css` | none | The dashboard page and its assets |
| `GET /dashboard/stream` | operator (viewer) | Server-Sent Events of delivery reports |
| `GET /dashboard/devices` | operator (viewer) | Registered devices inside a circle or polygon |
| `GET /dashboard/sso` | none | `{"sso":true}` when sign-in is on; the page then shows a Sign in button |
| `GET /dashboard/login` | none | `303` to the identity provider, with a fresh state, nonce and PKCE challenge, and a cookie without which the sign-in cannot be finished. `?org=acme` signs in to that [organisation](security.md#several-organisations) and `?org=*` to the whole deployment, for people with a role in several; without it they are asked. `404` when sign-in is off |
| `GET /dashboard/auth/callback` | none | Where the provider sends the browser back. On success: the session cookie and `303` to `/dashboard`. A plain-text page otherwise: `400` (expired, reused or incomplete link), `401` (token not valid), `403` (no group with a role), `503` (provider unreachable) |
| `POST /dashboard/logout` | operator (viewer) | Ends this session and clears its cookie; `{"logout_url":"..."}` is the provider's own sign-out page, or `null` |
| `GET /dashboard/whoami` | operator (viewer) | The key's operator, role and expiry |
| `GET /health`, `/ready`, `/metrics` | none | Operational endpoints (both binaries) |
| `GET /connect/{device_id}` (worker) | ticket | WebSocket upgrade |
| `GET /admin/presence/{device_id}` (worker) | operator (viewer) | Which worker holds a device's socket |

## `POST /devices/register`

Registers a device at a location and issues its token. **Rate limit:** default 5 req/s, burst 10, per client IP.

**Enrolment key.** With `DEVICE_ENROLMENT=key` (the default when `PULSEGRID_ENV=production`) the request needs an enrolment key, made by an admin with [`POST /admin/enrolment-keys`](#enrolment-keys), in the `X-Enrolment-Key` header. With `DEVICE_ENROLMENT=open` (the default otherwise) a key is optional, but one that is sent is still checked and counted. Each registration takes one of the key's places; deleting the device later does not give it back.

```jsonc
// Request (X-Enrolment-Key: pgek_...)
{ "lat": 24.8607, "lon": 67.0011 }

// Response 200 (further fields may be present)
{
  "device_id": "c8b00808-8462-459f-ac73-f59dbbe28f32",
  "token": "eyJ0eXAi...",
  "token_expires_in_secs": 2592000,
  "shard_prefix": "tkrt"
}
```

| Status | When |
|---|---|
| `200` | Registered |
| `400` | `lat` ∉ [-90, 90] or `lon` ∉ [-180, 180] |
| `401` | No enrolment key when one is needed, or a key that is unknown, revoked, expired or used up. The answer does not say which. |
| `429` | Rate limit exceeded |
| `500` | Database or other internal failure |

## `POST /devices/token`

Gives the device a new token. **Requires** `Authorization: Bearer <token>` with a token that is still valid, so renew it well before it expires; after that the device must register again. The old token keeps working until its own expiry. Revoking or deleting the device ends both.

```jsonc
// Response 200
{ "token": "eyJ0eXAi...", "token_expires_in_secs": 2592000 }
```

| Status | When |
|---|---|
| `200` | Renewed |
| `401` | Missing, invalid or expired token, or the device was revoked or deleted |
| `429` | Rate limit exceeded |

## `POST /devices/ws-ticket`

Trades the device's token for a **single-use ticket** (valid for `WS_TICKET_TTL_SECS`, default 30 s) and tells it which worker to connect to. **Requires** `Authorization: Bearer <token>`.

```jsonc
// Response 200
{
  "ws_url": "ws://localhost:8081",   // null if no worker currently leases the device's shard
  "ticket": "…",
  "shard_prefix": "tkrt"
}
```

| Status | When |
|---|---|
| `200` | Ticket issued (check that `ws_url` is not `null`) |
| `401` | Missing, invalid or expired token, or the device was revoked |
| `429` | Rate limit exceeded |

## `PUT /devices/location`

Updates the authenticated device's location. **Requires** `Authorization: Bearer <token>`.

```jsonc
// Request
{ "lat": 24.9, "lon": 67.1 }

// Response 200
{ "shard_prefix": "tkrt", "shard_changed": false, "ws_url": null }
```

If `shard_changed` is `true`, the device now belongs to a different shard. Its open socket is sent a `shard_changed` control message and then **closed**; the device must request a new ticket and reconnect to the new worker (`ws_url` in the response names it, and may be `null` if no worker leases the new shard yet).

| Status | When |
|---|---|
| `200` | Updated |
| `400` | Invalid coordinates |
| `401` | Missing, invalid, or expired token |
| `404` | Device id in token not found |
| `429` | Rate limit exceeded |

## `DELETE /devices/me`

Deregisters the authenticated device. `204` on success; `401` without a valid token.

## `POST /alerts`

Dispatches an alert to every shard its area reaches: a circle, or one or more polygons. **Requires** the operator key. **Rate limit:** default 2 req/s, burst 5, per client IP.

```jsonc
// Request
{
  "lat": 24.8607, "lon": 67.0011,
  "radius_meters": 5000,                 // 1 .. 500000
  "severity": "critical",                // "info" | "warning" | "critical" (lowercase)
  "title": "Earthquake Warning",         // 1..200 chars
  "message": "Magnitude 5.2 detected nearby",  // 1..2000 chars
  "expires_in_seconds": 3600,            // optional, 1 .. 2592000 (30 days), counted from when it is sent
  "send_at": "2026-12-24T09:00:00+05:00", // optional: send it then (RFC 3339), at most 30 days ahead
  "language": "en",                      // optional: what title and message are in
  "translations": {                      // optional, at most 20
    "ur": { "title": "زلزلے کی وارننگ", "message": "قریب ہی 5.2 شدت کا زلزلہ" }
  }
}

// Or, for a polygon, instead of lat, lon and radius_meters:
{
  "polygon": [[24.80, 66.85], [24.80, 67.10], [24.95, 66.85]],  // [lat, lon] corners
  "severity": "warning", "title": "Flooding", "message": "Move to higher ground"
}

// Or several shapes in one alert; the first one crosses longitude 180:
{
  "polygons": [
    [[-17.1, 179.8], [-17.1, -179.7], [-16.6, -179.7], [-16.6, 179.8]],
    [[-17.0, 178.8], [-17.0, 179.2], [-16.6, 179.2]]
  ],
  "severity": "critical", "title": "Tsunami", "message": "Go to high ground"
}

// Response 200 (all shards published) or 207 (some failed), abridged
{
  "alert_id": "29be0c7d-...",
  "shards_targeted": 4,
  "total_devices_notified": 5,           // legacy field, see the note below
  "per_shard": [
    { "shard_prefix": "tkrt", "devices_in_shard": 5 },
    { "shard_prefix": "tkrw", "devices_in_shard": 0 }
  ],
  "failed_shards": []
}
```

| Status | When |
|---|---|
| `200` | Every targeted shard was published |
| `202` | Scheduled: it has a `send_at` and is sent then (see below) |
| `207` | Partial: one or more shards listed in `failed_shards` were **not** reached |
| `400` | Validation error, or a `send_at` that has passed or is more than 30 days ahead |
| `401` / `403` | Missing or wrong operator key |
| `429` | Rate limit exceeded |

> **Reading `total_devices_notified`:** it is the sum of **registered devices** (Postgres rows) in the successfully published shards. It is a database count, **not** a count of live sockets that received the message. For live delivery use `GET /alerts/{id}` or the worker's telemetry (`delivered`, `dropped`, `filtered_out`).

An alert without `expires_in_seconds` applies until it is cancelled.

**Scheduled alerts.** With `send_at`, the alert is stored and nothing is published yet. The answer is `202`:

```jsonc
{ "alert_id": "29be0c7d-...", "status": "scheduled", "send_at": "2026-12-24T04:00:00Z", "shards_targeted": 4 }
```

Every coordinator looks for due alerts once a second, so the alert goes out within about a second of its time, and only one coordinator sends it. It then carries `send_at` as its `created_at`, which is what devices see, and an expiry counts from that time. If some shards cannot be reached (NATS is down, say), the coordinator tries those again every 5 seconds until they are reached, or the alert is cancelled or expires. Until it is due, the alert can be changed (`PATCH`, which can also move `send_at`) or cancelled; neither reaches any device, since none has it. Its status is `scheduled` until a coordinator takes it to send it, and `active` from then on. `GET /alerts/{id}` lists its shards once it has been published to them. See [ADR 0017](adr/0017-scheduled-alerts.md).

**Polygons.** Give one of `polygon`, `polygons`, or all of `lat`, `lon` and `radius_meters`; more than one, or none, is `400`. A polygon has 3 to 100 corners as `[lat, lon]` pairs (repeating the first at the end is allowed), between latitudes -85 and 85. Its edges may not cross, and it must fit within 500 km of its centre. An edge takes the shorter way round, so one from longitude 179 to -179 crosses longitude 180; a polygon may not go around a pole. Edges are straight lines on a Web Mercator map, like the dashboard's, so the devices that get the alert are exactly those inside the shape drawn there. The stored and delivered alert keeps `center` and `radius_meters`, which then describe a circle around the polygon, and adds `polygon`. `devices_in_radius` counts the devices inside the polygon. See [routing](routing.md#polygons).

**Several shapes.** `polygons` is a list of 1 to 20 such polygons, with at most 500 corners together. The alert reaches the devices inside any of them; they may touch or overlap. The whole area must fit within 500 km of its centre. The stored and delivered alert has `polygons` instead of `polygon` when there are several shapes or one that crosses longitude 180, and `polygon` otherwise, whichever of the two it was sent with. See [ADR 0019](adr/0019-areas-of-several-shapes-and-longitude-180.md).

**Languages.** `translations` gives the title and message in other languages, by language tag (BCP 47: `ur`, `pt-BR`), with the same limits on length. Tags are stored in lower case. A tag that is not valid, the same one twice, or one equal to `language` is `400`. A device that names its language when it [connects](#get-connectdevice_idticketticket-websocket-worker) gets only the text that suits it: the tag it asked for, then shorter forms of it (`ur-pk`, then `ur`), then another variant of the same language, and otherwise the main `title` and `message`. PulseGrid does not translate anything itself. See [ADR 0018](adr/0018-alerts-in-several-languages.md).

**For one organisation.** An operator whose key has an [organisation](security.md#several-organisations) sends to its devices only, and the counts in the answer are of those. An operator without one reaches every device, or with `"org": "acme"` those of that organisation. Naming another organisation than one's own is refused with `403`. The alert carries `"org"` wherever it is shown.

## `PATCH /alerts/{id}`

Changes an alert that still applies and sends the new revision to the devices inside its area. An alert that is still `scheduled` is changed in place instead: it stays at revision 1, nothing is published, and it is sent with the changes when it is due. **Requires** the operator key. **Rate limit:** as `POST /alerts`, but counted separately from it, together with cancelling.

```jsonc
// Request: at least one of these fields
{ "severity": "warning", "title": "...", "message": "...", "expires_in_seconds": 600 }   // counted from now
// For a scheduled alert, also "send_at"; its expires_in_seconds counts from the send time,
// and moving send_at without one moves the expiry by as much.
// "translations" replaces all translations; {} removes them.

// Response 200 (all shards published) or 207 (some failed)
{ "alert_id": "29be0c7d-...", "status": "active", "revision": 2,
  "shards_targeted": 4, "shards_published": 4, "failed_shards": [] }
```

If the alert has translations, a new `title` or `message` needs `translations` too, or devices in other languages would keep the old wording. The area and `language` cannot be changed, and an expiry cannot be removed, only moved. To warn another area, cancel the alert and send a new one.

| Status | When |
|---|---|
| `200` | Every shard was published |
| `207` | The change is saved, but the shards in `failed_shards` were **not** told. Send the request again (it makes another revision) |
| `400` | Nothing to change, a value out of range, or new text without new translations for an alert that has some |
| `404` | Unknown alert |
| `409` | The alert was cancelled or has expired, or a `send_at` for an alert that was already sent |
| `422` | An unknown field, such as `radius_meters` |

## `POST /alerts/{id}/cancel`

Calls an alert off. Every device connected in the alert's shards is sent `alert_cancelled`; a device that is away gets it when it reconnects. **Requires** the operator key. The body is optional: `{"reason": "false alarm"}` (1 to 500 characters, shown to devices).

Answers like `PATCH`, with `"status": "cancelled"`. A scheduled alert cancelled before it is due is never sent, and no device is told (`shards_published` is 0). It cannot be undone, and it is safe to repeat: the first time and reason stay and are published again. Do that after a `207`. `404` for an unknown alert.

## `GET /alerts` and `GET /alerts/{id}`

Operator only. Each alert has its newest content, a `status` (`scheduled`, `active`, `expired` or `cancelled`), `cancelled_at` and `cancel_reason`, and, if they apply, `expires_at`, `revision` (left out for the first) and `updated_at`. A scheduled alert also has `send_at`, and `sent_at` once a coordinator took it to send it. `GET /alerts?limit=N` lists the newest alerts first (default 20, at most 100). `GET /alerts/{id}` returns the alert, the shards it was published to, and what the workers reported delivering to live sockets when it was first sent (updates are not added). `404` for an unknown id.

## Admin endpoints

| Endpoint | Effect |
|---|---|
| `POST /admin/devices/{id}/revoke` | The device's token stops working **at once** (`ws-ticket` answers `401`), and any open socket is sent `{"type":"revoked"}` and closed. The device record stays. `204` on success. |
| `DELETE /admin/devices/{id}` | Deregisters the device. `204` on success, `404` if unknown. |
| `POST /admin/sessions/revoke` | Ends every dashboard sign-in session at once (operator keys are not affected). With `?org=acme`, or for an admin of an organisation, only the sessions limited to that organisation. `{"revoked":true,"org":null,"generation":3}`; `404` when sign-in is off. |
| `GET /admin/audit` | The audit trail, newest first. Optional filters `operator` (a key's name, or `sso:<name>` for a signed-in person), `action` (`alert.dispatch`, `alert.update`, `alert.cancel`, `device.revoke`, `device.delete`, `access.denied`, `session.start`, `session.end`, `sessions.revoke`, `enrolment_key.create`, `enrolment_key.revoke`) and `target` (an alert or device id); `limit` (default 50, at most 200) and `before` (the smallest `id` of the previous page) for paging. An unknown action or an invalid operator name is a `400`. |

Every successful dispatch, update and cancellation of an alert, revoke and delete, and every enrolment key made or revoked, is recorded with the name and role of the operator whose key was used. So is every request of a known operator that was refused, as `access.denied` with the method and path as the target and `expired` or `forbidden` as the outcome. A request with an unknown key names no one and is not recorded.

```json
[{"id":42,"at":"2026-12-08T10:15:02.511Z","operator":"alice","role":"dispatcher","action":"alert.dispatch",
  "target":"6f1c...","outcome":"ok","request_id":"7d3e..."}]
```

`outcome` is `scheduled` for an alert sent with `send_at` (it is not recorded again when it goes out), `partial` for an alert, update or cancellation that answered `207`, and for a key revocation whose devices could not all be put on the fast revocation list in Redis (they are still refused, by the database check). `role` is empty for entries written before roles existed. Send your own `X-Request-Id` to find the entry again easily.

### Enrolment keys

A key is `pgek_` and 43 random characters. Only its SHA-256 hash is stored, so the key is in the answer that makes it and nowhere else: keep it then. The dashboard has a section for these keys, which admins see. See [ADR 0015](adr/0015-enrolment-keys-for-device-registration.md).

```jsonc
// POST /admin/enrolment-keys
{ "name": "field team, Karachi", "expires_in_seconds": 2592000, "max_devices": 500, "org": "acme" }

// Response 201
{
  "key": "pgek_4bX...",              // shown only here
  "id": "0b5e...", "name": "field team, Karachi", "key_prefix": "pgek_4bX9k2Q",
  "created_by": "alice", "created_at": "2026-12-18T09:00:00Z",
  "expires_at": "2027-01-17T09:00:00Z", "max_devices": 500,
  "devices_enrolled": 0, "revoked_at": null, "status": "active"
}
```

| Field | Rule |
|---|---|
| `name` | Required. 1 to 64 characters, no control characters. |
| `expires_in_seconds` | Optional, 1 to 31,536,000 (a year). Without it the key does not expire. |
| `org` | Optional. The [organisation](security.md#several-organisations) that devices registering with the key belong to. An organisation's admin can leave it out, and can name no other. |
| `max_devices` | Optional, 1 to 10,000,000. Without it there is no limit. |

`400` for a value outside these rules, `422` for a missing name or an unknown field.

`GET /admin/enrolment-keys` lists every key, newest first, without the keys themselves. `status` is `active`, `expired`, `used_up` (`max_devices` registrations made) or `revoked`.

`POST /admin/enrolment-keys/{id}/revoke` stops the key: no device can register with it any more. Devices that already did keep working, unless the body is `{"revoke_devices": true}`: then each of them is revoked as by `POST /admin/devices/{id}/revoke` (tokens stop working at once, open sockets are told and closed). Use that when a key leaked and was used to register devices that should not exist. The answer is the key, as listed, with `devices_revoked`. Revoking again is harmless and keeps the first `revoked_at`; `404` for an unknown id.

## Dashboard endpoints

"operator" below means an operator key in `X-API-Key` or, when [sign-in](security.md) is on, the dashboard session cookie. With the cookie, a request other than `GET`, `HEAD` or `OPTIONS` (here and on `/alerts` and `/admin/*`) must also send `X-PulseGrid-CSRF: 1`, or it gets `403`.

| Endpoint | Auth | Notes |
|---|---|---|
| `GET /dashboard`, `/dashboard/app.js`, `/dashboard/app.css` | none | Static, embedded in the binary; the page carries a strict Content-Security-Policy |
| `GET /dashboard/stream` | operator (viewer) | Server-Sent Events. One `delivery` event per shard per alert; a client that falls behind gets a `lagged` event with the number of events it missed |
| `GET /dashboard/devices?lat=&lon=&radius_meters=` or `?polygon=lat,lon;lat,lon;...` | operator (viewer) | Registered devices inside the circle or polygon (put <code>&#124;</code> between several polygons), **at most 500** (the `limit` parameter can only lower that). `org` limits them to the devices of one organisation |
| `GET /dashboard/whoami` | operator (viewer) | `{"operator":"dan","role":"dispatcher","org":null,"expires_at":"2027-04-01T00:00:00Z"}` (`org` is `null` for an operator of the whole deployment, `expires_at` is `null` for a key that never expires). The page shows it and turns off sending for a viewer. |

```jsonc
// event: delivery   (data is one JSON object)
{ "alert_id": "...", "kind": "alert", "shard_prefix": "tkrt", "delivered": 50, "dropped": 0,
  "filtered_out": 0, "broadcast_duration_us": 146, "worker_id": "...", "at": "2026-11-01T11:13:25.62Z" }

// kind is "alert", "update" or "cancellation"

// GET /dashboard/devices response
{ "devices": [ { "id": "...", "lat": 24.86, "lon": 67.0, "shard_prefix": "tkrt" } ],
  "truncated": false, "limit": 500 }
```

Device positions are personal data. The list is operator-only and capped on purpose.

## `GET /connect/{device_id}?ticket=<ticket>` (WebSocket, worker)

Upgrades to a WebSocket. The one-time ticket from `POST /devices/ws-ticket` is the only credential; it travels in the query string, which is why it is single use and expires in seconds. An optional `shard_prefix=<prefix>` query parameter is a hint: if it disagrees with where the device really is, the connection is refused. The worker takes the device's real shard and position from the coordinator's record in Redis, never from the client.

| Status | When |
|---|---|
| `101` | Upgrade accepted |
| `401` | Ticket invalid, expired or already used; or the device is revoked |
| `403` | The ticket was issued for a different device |
| `409` | The device's location is not known (or invalid); request a new ticket |
| `421` | This worker does not own the device's shard (the JSON body may carry the right `ws_url`), or the client's `shard_prefix` hint is stale |
| `429` | WebSocket connect rate limit exceeded |
| `503` | A backend (Redis) is unavailable |

After the upgrade the worker first sends any replayed alerts as binary frames, then `{"type":"replay_complete","replayed":N}`. `N` counts alerts; cancellations the device missed are sent too and not counted. If NATS or Redis is failing over, the replay is tried again until it succeeds or the device disconnects, and live alerts can arrive before it is complete. From then on:

| Direction | Frame | Content |
|---|---|---|
| server → device | binary | One alert as UTF-8 JSON (`id`, `center`, `radius_meters`, `severity`, `title`, `message`, `created_at`, and, if they apply, `language`, `translations`, `polygon` or `polygons`, `expires_at`, `revision`, `updated_at`) |
| server → device | text | `{"type":"replay_complete","replayed":N}`, `{"type":"shard_changed","shard_prefix":"…","ws_url":"…"}`, `{"type":"shard_moved","shard_prefix":"…"}`, `{"type":"revoked"}`, `{"type":"pong"}`, `{"type":"alert_cancelled","alert_id":"…","cancelled_at":"…","reason":"…"}` (`reason` may be left out) |
| device → server | text | `{"type":"ack","alert_id":"…","created_at":"…"}`: echo the alert's `id` and the time of what you received: `updated_at` if the alert has one, otherwise `created_at`, or a cancellation's `cancelled_at`. The worker stores it as the replay cursor |
| device → server | text | `{"type":"ping"}`: answered with `{"type":"pong"}`. For apps that cannot see the protocol's own pings, as in browsers: no answer means that the connection is dead. Every 30 s is enough |
| both | ping / pong / close | The worker pings every 25 s, closes a connection silent for 90 s, and answers a client's close handshake |
| device → server | any | A message or frame over 16 KiB closes the connection; acknowledgements are about 100 bytes |

**Language.** Add `&lang=<tag>` to the URL (`ur`, `pt-BR`; `pt_BR` works too) to get alerts in that language, live and replayed. The alert then has one title and message, and `language` says what they are in, if known. Without `lang`, or with one that is not a language tag, the alert comes with all its `translations`, and the device can choose. Give it on every connection: it is not remembered.

The [JavaScript client](../clients/js/README.md) does all of the following, and the reconnecting, for you.

**What a device must do with alerts:**

- Acknowledge only after `replay_complete`: until then a new alert can arrive before older ones that were missed, and its acknowledgement would say that those had arrived too. Then acknowledge the newest.

- The same `id` can arrive more than once. Keep the one with the highest `revision` (no `revision` means 1).
- Stop showing an alert at its `expires_at`.
- On `alert_cancelled`, remove the alert, and ignore any later frame with that `id`. If the `id` is unknown, ignore the message.

`shard_moved` means the device's shard was handed to another worker of a [pool](adr/0011-worker-pools-with-rendezvous-hashing.md) (a scale up or down). The connection is closed after it; request a new ticket, which names the new worker, and reconnect. If the ticket's `ws_url` is `null`, retry after a second or two: the new worker is claiming the shard. Alerts sent in between are replayed.

## Operational endpoints (both binaries)

| Endpoint | Response |
|---|---|
| `GET /health` | Liveness: `200` while the process is up |
| `GET /ready` | Readiness. The coordinator probes Postgres, Redis and NATS; the worker reports whether it holds its shard leases and its shard subscriptions are up, and lists its shards (and, in a pool, the pool's name, member count and size). Use it for load balancer and orchestrator checks. |
| `GET /metrics` | Prometheus text format, see [Observability](operations.md#observability) |

## `GET /admin/presence/{device_id}` (worker)

Operator only (any role). Returns the `instance_id` of the worker holding that device's socket (`200`, plain text), or `404` `no presence record` if it is not connected or its heartbeat expired. `500` if Redis fails.
