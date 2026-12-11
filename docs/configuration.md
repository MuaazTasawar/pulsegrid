# Configuration Reference

[← Back to the README](../README.md) · [All docs](README.md)

Every environment variable the coordinator and the worker read. The templates are `.env.example` (host) and `.env.docker.example` (containers).

All configuration is via environment variables (a `.env` file is loaded with `dotenvy` if present; real environment variables win over `.env`). `.env.example` is the template for host runs (`cargo run`); `.env.docker.example` is the template for containers. On Windows, `.\scripts\gen-secrets.ps1` creates or updates `.env` with real random secrets.

| Variable | Used by | Required | Default | Description |
|---|---|---|---|---|
| `PULSEGRID_ENV` | both | ❌ | `dev` | `dev` or `production`. In production, weak or placeholder secrets make the services **refuse to start**. |
| `DATABASE_URL` | coordinator | ✅ | none | Postgres connection string. The worker does **not** use Postgres. |
| `REDIS_URL` | both | ✅ | none | Redis URL (leases, tickets, locations, cursors, presence). |
| `NATS_URL` | both | ✅ | none | NATS URL. The server must have **JetStream enabled** (`-js`). |
| `JWT_SECRET` | coordinator | ✅ for HS256 | none | HS256 signing secret for device tokens (32+ characters in production). Not used when Ed25519 keys are configured. Only the coordinator needs it: workers authenticate sockets with tickets, not tokens. |
| `JWT_PRIVATE_KEY_PATH`, `JWT_PUBLIC_KEY_PATH` | coordinator | ❌ | unset | Use **Ed25519** instead of HS256: the coordinator signs with the private key and verifies with the public one. Set both or neither. |
| `DEVICE_TOKEN_TTL_HOURS` | coordinator | ❌ | `720` | Device token lifetime (30 days). |
| `WS_TICKET_TTL_SECS` | coordinator | ❌ | `30` | How long a WebSocket ticket stays valid (it is also single use). |
| `OPERATOR_API_KEYS` | both | ❌ | empty | Comma-separated operator keys, sent as `X-API-Key` (32+ characters in production). Each entry is `name[;role=viewer\|dispatcher\|admin][;expires=YYYY-MM-DD]:key`, for example `alice:<key>,vera;role=viewer:<key>,ci;role=dispatcher;expires=2027-03-31:<key>`. The name is what the audit trail and the logs record; a key without a name is called `operator-N` (its position in the list). A **viewer** may read alerts, the dashboard and presence; a **dispatcher** may also send alerts; an **admin** may also revoke and delete devices and read the audit trail. No role means admin, so lists written before roles keep working. `expires` is the last day (UTC) the key works; a key without it never expires. An unknown role or attribute, or a bad date, stops the service from starting. The same name twice gives one operator two keys, for rotation; one name has one role. **Empty means every privileged call is refused.** |
| `COORDINATOR_PORT` | coordinator | ❌ | `8080` | HTTP listen port (`.env.example` sets `8090`). |
| `LOG_FORMAT` | both | ❌ | `pretty` | `pretty` or `json` (one JSON object per line). |
| `RATE_LIMIT_REGISTER_PER_SEC` / `_BURST` | coordinator | ❌ | `5` / `10` in `.env.example` | Registration limit: requests **per second** per client IP, plus a burst allowance. |
| `RATE_LIMIT_LOCATION_PER_SEC` / `_BURST` | coordinator | ❌ | `10` / `20` in `.env.example` | Limit for device calls such as location updates, and for operator reads. |
| `RATE_LIMIT_ALERTS_PER_SEC` / `_BURST` | coordinator | ❌ | `2` / `5` in `.env.example` | Limit for `POST /alerts`. |
| `RATE_LIMIT_DISABLED` | both | ❌ | `false` | `true` turns the rate limits off (**load testing only**). |
| `TRUST_PROXY_HEADERS` | both | ❌ | `false` | Take the client IP from `X-Forwarded-For` (only behind a proxy you control). |
| `DEVICE_RETENTION_DAYS` | coordinator | ❌ | `90` | Devices inactive for longer are deleted by the sweep. |
| `ALERT_RETENTION_DAYS` | coordinator | ❌ | `365` | Alerts (and their delivery rows) older than this are deleted. |
| `AUDIT_RETENTION_DAYS` | coordinator | ❌ | `730` | Operator audit entries (`operator_actions`) older than this are deleted. |
| `RETENTION_SWEEP_INTERVAL_MINUTES` | coordinator | ❌ | `60` | How often the sweep runs. |
| `ALERT_STREAM_MAX_AGE_SECS` | both | ❌ | `3600` | How long alerts stay in the JetStream stream, i.e. how far back a device can be replayed. |
| `FANOUT_WORKER_PORT` | worker | ❌ | `8081` | HTTP/WS listen port. |
| `FANOUT_WORKER_SHARD_PREFIXES` | worker | one of the two | none | Fixed shards: comma-separated 4-char geohash prefixes this instance leases, all or nothing. |
| `FANOUT_WORKER_SHARD_POOL` | worker | one of the two | none | Pool mode: the shards a pool of workers shares out among its live members (geohash prefixes of 1 to 4 characters; `tkr` stands for `tkr0` to `tkrz`; at most 1024 shards). Every member of a pool must have the same value. See [ADR 0011](adr/0011-worker-pools-with-rendezvous-hashing.md). |
| `FANOUT_WORKER_POOL_NAME` | worker | ❌ | `default` | The pool's name (lowercase letters, digits, `-`, at most 32). Workers with the same name and Redis form one pool. |
| `WORKER_PUBLIC_URL` | worker | ❌ | `ws://localhost:<port>` | URL handed to clients in tickets (`ws://` or `wss://`). Set it to an address clients can reach. In a pool it is also the worker's name, so it must differ per worker; `{hostname}` in it is replaced with `HOSTNAME` (the pod name in Kubernetes). |
| `SHARD_LEASE_TTL_SECS` | worker | ❌ | `30` | How long a worker's claim on its shards survives if the worker stops renewing it. |
| `WS_CONNECT_RATE_PER_SEC` / `WS_CONNECT_BURST` | worker | ❌ | `50` / `100` | Limit on WebSocket connects per client IP. |
| `REPLAY_MAX_ALERTS` | worker | ❌ | `50` | Most alerts replayed on one connect (1 to 500); the newest are kept. |
| `RUST_LOG` | both | ❌ | `info` | `tracing` filter, e.g. `info,api_coordinator=debug,fanout_worker=debug`. |

**Default local ports** (from `docker-compose.yml` / `.env.example`):

| Service | Host port | Notes |
|---|---|---|
| PostgreSQL | `5435` → 5432 | Remapped to avoid clashing with a local Postgres |
| Redis | `6382` → 6379 | Remapped for the same reason |
| NATS | `4222` | Default client port; JetStream on |
| api-coordinator | `8090` | |
| fanout-worker | `8081` | |
