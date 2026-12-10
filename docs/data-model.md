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
    }
    ALERTS {
        uuid id PK
        double center_lat
        double center_lon
        double radius_meters
        varchar severity "info / warning / critical"
        text title
        text message
        timestamptz created_at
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
        varchar action "alert.dispatch / device.revoke / device.delete / access.denied"
        text target "alert id, device id, or method and path"
        varchar outcome "ok / partial / expired / forbidden"
        text request_id "X-Request-Id of the call"
    }
    ALERTS ||--o{ ALERT_DELIVERIES : "published to"
```

**Indexes:** `devices(shard_prefix)`, `devices(geohash)`, `alert_deliveries(alert_id)`, `operator_actions(at)`, `operator_actions(operator, at)`, `operator_actions(target)` (see `migrations/` for the full definition).

**`alert_deliveries` is the delivery record.** One row per shard an alert was *successfully published to*, written idempotently, with the device count at publish time. A statement like "this alert hit N shards covering M devices" should be computed by aggregating this table, not by trusting in-memory state. Shards that failed to publish get **no** row. Deleting an alert (retention) cascades to its rows.

**`operator_actions` records who did what.** Every privileged change made through the API (dispatching an alert, revoking a device, deleting a device) gets a row naming the operator whose key was used, the target, the outcome and the request id, which links the row to that request's log lines. Only changes that happened are recorded, plus refusals of known operators: an expired key or a role too low gets an `access.denied` row whose target is the method and path. An unknown key or a failed call (for example `404`) leaves no row. The `role` column (migration 0005) is empty for rows written before roles existed. The row is written after the change; if that write fails, the change stands, the full record goes to the log at `ERROR` and `pulsegrid_audit_write_failures_total` is incremented. Rows older than `AUDIT_RETENTION_DAYS` are deleted by the retention sweep. Read it with [`GET /admin/audit`](api.md#admin-endpoints).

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
| Replay cursor | fanout-worker | limited (`ACK_CURSOR_TTL_SECS` in `replay.rs`), so it expires if the device stays away long enough | The `created_at` of the latest alert the device acknowledged; only moves forward |
| Delivery counters | fanout-worker | limited (see `AlertStatsStore` in `redis.rs`) | Per-alert, per-shard counts of what the workers delivered (shown by `GET /alerts/{id}`) |

### NATS and JetStream

| Name | Published by | Consumed by | Persistence | Purpose |
|---|---|---|---|---|
| `alerts.geo.<prefix>` | api-coordinator (durable JetStream publish) | fanout-worker that holds `<prefix>`; replay reads the stream | JetStream stream **`ALERTS`** (subjects `alerts.geo.>`, file storage, one replica), kept for `ALERT_STREAM_MAX_AGE_SECS` (default 3600) | One subject per shard. Live delivery uses a plain subscription; replay reads the stored copy. |
| `control.device.<device_id>` | api-coordinator | fanout-worker (subscribes to `control.device.*`) | core NATS, not persisted | Tells whichever worker holds a device's socket to forward a message or close it: `revoked`, `shard_changed`, `location_updated` |
| `telemetry.delivery` | fanout-worker | api-coordinator (relays to dashboards) | core NATS, fire and forget | One `DeliveryTelemetry` per shard per alert: `alert_id`, `shard_prefix`, `delivered`, `dropped`, `filtered_out`, `broadcast_duration_us`, `worker_id`, `at` |
