# Troubleshooting

[← Back to the README](../README.md) · [All docs](README.md)

Common symptoms, their likely cause and the fix.

| Symptom | Likely cause | Fix |
|---|---|---|
| `DATABASE_URL not set` (or `REDIS_URL` / `NATS_URL` / `JWT_SECRET`) at startup | Missing `.env` or env var | Copy `.env.example` to `.env` (or run `.\scripts\gen-secrets.ps1`); run from the repo root |
| A service logs `waiting for a dependency` and does not listen yet | Postgres, Redis or NATS is not reachable | The log line names it and the cause. Start it, or fix its URL; the service carries on by itself within `STARTUP_WAIT_SECS` (default 60 s) |
| `FANOUT_WORKER_SHARD_PREFIXES must list at least one prefix` | Empty/missing prefix list | Set it, e.g. `tkrt,tkrw,tkrs,tkrv` |
| Worker refuses to start because a shard is already leased | Another worker, or a crashed one whose lease has not expired | Stop the other worker, wait `SHARD_LEASE_TTL_SECS` (default 30 s), or delete the `shard-worker:<prefix>` keys in Redis |
| `ws_url` is `null` in a ticket | No running worker leases the device's shard | Start a worker whose `FANOUT_WORKER_SHARD_PREFIXES` includes it, or retry later |
| WebSocket connect returns **401** | Ticket expired (30 s), already used, or the device was revoked | Ask for a new ticket and connect immediately; tickets are single use |
| WebSocket connect returns **403** | The ticket belongs to a different device than the path id | Use the `device_id` and the ticket from the same device's token |
| WebSocket connect returns **409** | The device's location is not known | Request a new ticket; if it persists, re-register the device |
| WebSocket connect returns **421** | This worker does not lease the device's shard, or your `shard_prefix` hint is stale | Use the `ws_url` from a fresh ticket; drop the `shard_prefix` parameter |
| `POST /alerts` returns **401** | Missing, wrong or expired `X-API-Key` | Send one of the keys in `OPERATOR_API_KEYS`; if that list is empty, every privileged call is refused. The service logs an `ERROR` at startup for each expired key |
| An operator call returns **403** `this needs the ... role` | The key's role is too low | Use a key with that role, or change the entry's `role=` and restart (viewer < dispatcher < admin) |
| A service refuses to start: `OPERATOR_API_KEYS entry for ...` | A misspelt role or attribute, or a date not written `YYYY-MM-DD` | Fix the entry; only `role=`, `org=` and `expires=` are allowed, and a name has one role and one organisation |
| `POST /alerts` returns **207** | NATS unreachable or slow for some shards | Check `failed_shards`, NATS health, and the coordinator logs |
| `429 Too Many Requests` | Per-IP rate limit | Slow down; for load tests start the coordinator with `RATE_LIMIT_DISABLED=true` |
| `loadgen` fails to register or connect devices | Rate limits, or no worker for the shard | Disable the coordinator's rate limits for the test; check a worker is running |
| Alert returns 200 but a device sees nothing | Device not connected, outside the circle, queue full (`dropped`), or connected to a shard that was not targeted | Check the worker log line `alert fanned out to shard` (`delivered`, `dropped`, `filtered_out`) or watch the dashboard |
| Dashboard says "operator key was rejected" | Wrong or expired key | Paste a current key from `OPERATOR_API_KEYS` |
| Dashboard's Send button is greyed out | The key has the viewer role | Use a dispatcher or admin key to send |
| Dashboard map is blank | No internet access for Leaflet or tiles | Check the browser console; the page needs cdnjs and OpenStreetMap |
| Compose says it cannot find `.env.docker` | The container config was never created | Run `.\scripts\gen-secrets.ps1 -Docker` ([Run everything in Docker](../README.md#run-everything-in-docker)) |
| Compose app services can't reach Postgres/Redis/NATS | `.env.docker` was edited to use `localhost` | Restore service names and container ports from `.env.docker.example` ([Run everything in Docker](../README.md#run-everything-in-docker)) |
| Integration tests fail to start containers | Docker not running | Start Docker; `testcontainers` needs it |
| After unpacking changed files, tests still show the old behavior | Cargo compares file times and the new files looked older | Touch the changed files so cargo rebuilds, e.g. `Get-ChildItem crates -Recurse -Include *.rs \| ForEach-Object { $_.LastWriteTime = Get-Date }` |
| PowerShell refuses a downloaded script | The file is marked as downloaded | `Unblock-File .\scripts\<name>.ps1` |
| Port already in use | Another local service | Change the host-side ports in `docker-compose.yml` / `.env` |
