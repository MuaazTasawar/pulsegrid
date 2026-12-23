# Data model and keys

[← Back to the README](../README.md) · [All docs](README.md)

What is stored where: the Postgres tables, the Redis keys and the NATS subjects and streams.

- [Data Model](#data-model)
- [Redis & NATS Key / Subject Reference](#redis--nats-key--subject-reference)

## Data Model

```mermaid
erDiagram
    DEVICES {
        uuid id PK
        double lat
        double lon
        varchar geohash "7-char full precision"
        varchar shard_prefix "4-char shard key (indexed)"
        timestamptz registered_at
        timestamptz last_seen
        timestamptz revoked_at "set when an operator revokes the device"
        uuid enrolment_key_id FK "the key it registered with, if any"
    }
    ENROLMENT_KEYS {
        uuid id PK
        varchar name
        char key_hash "SHA-256 of the key, hex (unique)"
        varchar key_prefix "the key's first characters"
        varchar created_by "operator who made it"
        timestamptz created_at
        timestamptz expires_at "empty: does not expire"
        int max_devices "empty: no limit"
        int devices_enrolled
        timestamptz revoked_at
    }
    ALERTS {
        uuid id PK
        double center_lat
        double center_lon
        double radius_meters "for a polygon, a circle around it"
        jsonb polygon "[lat, lon] corners; empty for a circle"
        jsonb polygons "several of them, or one across longitude 180"
        varchar severity "info / warning / critical"
        text title
        text message
        text language "of title and message; empty: not said"
        jsonb translations "language tag: title and message"
        timestamptz created_at "for a scheduled alert, its send time"
        timestamptz expires_at "empty: does not expire"
        int revision "1, then one more per update"
        timestamptz updated_at "when the newest revision was made"
        timestamptz cancelled_at
        text cancel_reason
        timestamptz send_at "scheduled alerts only"
        timestamptz sent_at "when a coordinator took it to send it"
        text_array pending_shards "shards a scheduled alert has still to reach"
        timestamptz retry_at "when they may next be tried"
    }
    ALERT_DELIVERIES {
        uuid id PK
        uuid alert_id FK
        varchar shard_prefix
        timestamptz published_at
        int devices_in_shard
    }
    OPERATOR_ACTIONS {
        bigserial id PK
        timestamptz at
        varchar operator "name tied to the API key"
        varchar role "viewer / dispatcher / admin"
        varchar action "alert.dispatch / alert.update / alert.cancel / device.revoke / device.delete / access.denied / enrolment_key.create / enrolment_key.revoke / ..."
        text target "alert id, device id, or method and path"
        varchar outcome "ok / partial / scheduled / expired / forbidden"
        text request_id "X-Request-Id of the call"
    }
    ALERTS ||--o{ ALERT_DELIVERIES : "published to"
    ENROLMENT_KEYS |o--o{ DEVICES : "registered"
```

**Indexes:** `devices(shard_prefix)`, `devices(geohash)`, `devices(enrolment_key_id)`, `enrolment_keys(key_hash)` (unique), `alert_deliveries(alert_id)`, `alerts(retry_at) WHERE pending_shards IS NOT NULL`, `operator_actions(at)`, `operator_actions(operator, at)`, `operator_actions(target)` (see `migrations/` for the full definition).

**`alert_deliveries` is the delivery record.** One row per shard an alert was *successfully published to*, written idempotently, with the device count at publish time. A statement like "this alert hit N shards covering M devices" should be computed by aggregating this table, not by trusting in-memory state. Shards that failed to publish get **no** row. Deleting an alert (retention) cascades to its rows.

**`alerts` holds the newest revision only.** An update overwrites the content; who updated or cancelled an alert and when is in `operator_actions`.

**A scheduled alert waits in `alerts`.** It is inserted with `send_at` (also its `created_at`), `retry_at = send_at`, and in `pending_shards` every shard its area reaches (migration 0009). Each coordinator claims due rows with `FOR UPDATE SKIP LOCKED`: the claim sets `sent_at` and pushes `retry_at` a minute ahead, so no other coordinator takes the row while it is being sent, and one that stops halfway leaves it to be taken again. After publishing, `pending_shards` keeps only the shards that failed (tried again 5 seconds later), or becomes empty (NULL) when all were reached. A cancellation empties it too. See [ADR 0017](adr/0017-scheduled-alerts.md).

**`operator_actions` records who did what.** Every privileged change made through the API (dispatching, updating or cancelling an alert, revoking a device, deleting a device, making or revoking an enrolment key) gets a row naming the operator whose key was used, the target, the outcome and the request id, which links the row to that request's log lines. Only changes that happened are recorded, plus refusals of known operators: an expired key or a role too low gets an `access.denied` row whose target is the method and path. An unknown key or a failed call (for example `404`) leaves no row. The `role` column (migration 0005) is empty for rows written before roles existed. The row is written after the change; if that write fails, the change stands, the full record goes to the log at `ERROR` and `pulsegrid_audit_write_failures_total` is incremented. Rows older than `AUDIT_RETENTION_DAYS` are deleted by the retention sweep. Read it with [`GET /admin/audit`](api.md#admin-endpoints).

**`enrolment_keys` holds hashes, not keys.** A key is shown once, when it is made; a registration looks it up by its SHA-256 hash. `devices_enrolled` is raised in the transaction that inserts the device, under the key's row lock, so `max_devices` holds when many devices register at once; deleting a device does not lower it. Keys are never deleted, so the audit trail and `devices.enrolment_key_id` always point to one. See [ADR 0015](adr/0015-enrolment-keys-for-device-registration.md).

**Revocations are stored twice.** Redis holds the revocation list that every device request checks, because that check must be fast. `devices.revoked_at` is the durable record: every device endpoint reads the device row anyway and refuses a revoked one, so a revoked device stays locked out even if Redis loses its data (covered by `outage_test`).

**What Postgres does not hold:** the live state of delivery. Tickets, device locations, presence, replay cursors and delivery counters are short-lived Redis data, and the alert payloads that replay needs live in JetStream, not in Postgres.

Migrations live in `migrations/` and are embedded into the coordinator binary (`sqlx::migrate!`) and applied automatically on startup.

---

## Redis & NATS Key / Subject Reference

### Redis

Exact key names are an implementation detail of `crates/infra/src/redis.rs`; what matters is what each kind of data is for and how long it lives.

| Data | Written by | Lifetime | Purpose |
|---|---|---|---|
| `shard-worker:<prefix>` | fanout-worker (acquired at startup, refreshed, released on shutdown) | `SHARD_LEASE_TTL_SECS` (default 30 s), renewed while the worker lives | **Shard lease**: only one worker can hold a prefix, and the value is the worker's public WebSocket URL, which the coordinator hands out in tickets |
| `presence:<device_id>` | fanout-worker | 60 s, refreshed every 20 s | Which worker holds this device's socket. Powers `/admin/presence/{id}`. |
| WebSocket ticket | api-coordinator (issued), fanout-worker (consumed) | `WS_TICKET_TTL_SECS` (default 30 s), single use | Proves the coordinator authenticated the device a moment ago |
| Device location record | api-coordinator | device retention + 1 day | The device's shard and position as the coordinator knows them; the worker trusts this, never the client |
| Revocation mark | api-coordinator | token lifetime + 1 day | Blocks a revoked device's token |
| Replay cursor | fanout-worker | limited (`ACK_CURSOR_TTL_SECS` in `replay.rs`), so it expires if the device stays away long enough | The time (creation, update or cancellation) of the latest alert message the device acknowledged; only moves forward |
| Delivery counters | fanout-worker | limited (see `AlertStatsStore` in `redis.rs`) | Per-alert, per-shard counts of what the workers delivered (shown by `GET /alerts/{id}`) |

### NATS and JetStream

| Name | Published by | Consumed by | Persistence | Purpose |
|---|---|---|---|---|
| `alerts.geo.<prefix>` | api-coordinator (durable JetStream publish) | fanout-worker that holds `<prefix>`; replay reads the stream | JetStream stream **`ALERTS`** (subjects `alerts.geo.>`, file storage, one replica), kept for `ALERT_STREAM_MAX_AGE_SECS` (default 3600) | One subject per shard, carrying alerts, their updates (the alert again with a higher `revision`) and `alert_cancelled` messages. Live delivery uses a plain subscription; replay reads the stored copy. |
| `control.device.<device_id>` | api-coordinator | fanout-worker (subscribes to `control.device.*`) | core NATS, not persisted | Tells whichever worker holds a device's socket to forward a message or close it: `revoked`, `shard_changed`, `location_updated` |
| `telemetry.delivery` | fanout-worker | api-coordinator (relays to dashboards) | core NATS, fire and forget | One `DeliveryTelemetry` per shard per alert, update or cancellation: `alert_id`, `kind`, `shard_prefix`, `delivered`, `dropped`, `filtered_out`, `broadcast_duration_us`, `worker_id`, `at` |
