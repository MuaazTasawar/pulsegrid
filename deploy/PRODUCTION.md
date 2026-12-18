# Running PulseGrid in production (single server, Docker Compose)

This sets up one Linux server with automatic HTTPS. It is a single-instance
deployment: one Postgres, one Redis, one NATS, one coordinator, one worker.
See "What this does not give you" at the end.

Every command below uses the same shorthand. Set it once per shell:

```sh
export COMPOSE="docker compose --env-file .env.docker -f docker-compose.yml -f docker-compose.prod.yml"
```

`--env-file` is needed on every command, including `logs` and `ps`: Compose
reads the required values (domains, password) from it, and refuses to run
without them.

## Where the application image comes from

The server never compiles anything. On every push to `main`, after lint, unit
and integration tests all pass, CI builds one image that contains both
binaries and publishes it to GitHub Container Registry:

- `ghcr.io/muaaztasawar/pulsegrid:sha-<short commit>`: one specific commit
  (what to pin and to roll back to);
- `ghcr.io/muaaztasawar/pulsegrid:latest`: the newest `main`.

The image contains the two binaries only; secrets come from `.env.docker` at
run time.

Packages are private by default. The server needs to log in once with a
token that can read packages (a GitHub token with only the `read:packages`
scope), or you make the package public in its settings on GitHub:

```sh
echo "<token>" | docker login ghcr.io -u <github-user> --password-stdin
```

## What you need

- A Linux server with Docker and the Compose plugin, and this repository on it.
- Two DNS records (A and/or AAAA) pointing at the server's public address:
  one for the API and dashboard (`API_DOMAIN`, e.g. `api.example.com`) and one
  for device WebSockets (`WS_DOMAIN`, e.g. `ws.example.com`).
- The server's firewall allowing only SSH, 80 and 443 in. The overlay
  publishes nothing else; the firewall is the second layer.
- A published image: the CI run on `main` must have finished at least once.
- A Telegram account, to receive alerts (see "Monitoring and alerts").

## First start

1. Create the settings file and edit it:

   ```sh
   cp .env.docker.example .env.docker
   chmod 600 .env.docker
   ```

   In `.env.docker`:

   - `JWT_SECRET`, `OPERATOR_API_KEYS` and the database password are **not**
     set here. They are secret files in `deploy/secrets/`: create them before
     the first start (see "Secrets" below). A leftover value in this file is
     ignored (`deploy/deploy.sh` warns about a leftover `POSTGRES_PASSWORD`).
   - Uncomment and set `API_DOMAIN`, `WS_DOMAIN` and `ACME_EMAIL`.
   - Optionally `PULSEGRID_VERSION=sha-<short commit>` to run an exact build
     (the default is `latest`). Pinning is the better habit for production.

   The overlay runs the services with `PULSEGRID_ENV=production`, which makes
   them refuse weak or placeholder secrets at start-up. That refusal is the
   safety net: if a service exits right away, read its log first.

2. Set up alerting: follow "Monitoring and alerts" below (a Telegram bot,
   one number in `deploy/alertmanager/alertmanager.yml`, and one token file).
   Compose will not run any command until that token file exists.

3. Log in to the registry (above), then pull and start:

   ```sh
   $COMPOSE pull
   $COMPOSE up -d --no-build
   ```

   Caddy obtains the certificates for both names when it starts; follow it
   with `$COMPOSE logs -f caddy`. If DNS is wrong or 80/443 are not
   reachable, issuance fails and the log says so.

## Secrets

Six secrets are files in `deploy/secrets/` (git-ignored). Docker mounts
them into the containers under `/run/secrets/`, so they are not environment
values: they do not show up in `docker inspect`, in `$COMPOSE config` or in a
container's environment.

| File | Used by | What it is |
|---|---|---|
| `jwt_secret` | coordinator | Signs and verifies the device tokens. |
| `operator_api_keys` | coordinator, worker | The operator key (or several, comma separated): sends alerts, opens the dashboard and the worker's `/admin`. |
| `telegram_bot_token` | Alertmanager | The Telegram bot token (see "Monitoring and alerts"). |
| `postgres_password` | Postgres, backup service, Postgres exporter | The database password on its own: letters and digits only. |
| `database_url` | coordinator | The same password inside the connection URL. The two files must agree (`deploy/deploy.sh` checks). |
| `grafana_admin_password` | Grafana | The password of Grafana's `admin` user (see "Monitoring and alerts"). |

Create them once, on the server, in the repository directory. The signing
key and the operator key must be strong random values: production refuses
weak or placeholder secrets.

```sh
umask 077
mkdir -p deploy/secrets
openssl rand -hex 32 > deploy/secrets/jwt_secret
openssl rand -hex 32 > deploy/secrets/operator_api_keys
db=$(openssl rand -hex 24)
printf '%s\n' "$db" > deploy/secrets/postgres_password
printf 'postgres://pulsegrid:%s@postgres:5432/pulsegrid\n' "$db" > deploy/secrets/database_url
unset db
openssl rand -hex 24 > deploy/secrets/grafana_admin_password
chmod 700 deploy/secrets
chmod 444 deploy/secrets/*
```

**Why 444 inside a 700 directory.** Compose mounts each file with the
permissions it has on the server, and the containers do not run as your user
(the application as an unprivileged user, Alertmanager as `nobody`). A file
that only you can read cannot be read inside the container. The directory is
closed to other users of the server, so they cannot reach the files, while
the mount itself still works. If a service logs `cannot read
'/run/secrets/...': Permission denied`, this is the cause.

Do not put `JWT_SECRET`, `OPERATOR_API_KEYS`, `POSTGRES_PASSWORD` or
`DATABASE_URL` in `.env.docker`. If an old value is still there it is
ignored (the overlay blanks it), but delete it so that no copy of the
secret lies around.

**Rotating a secret.** Write a new file and move it into place, then recreate
the services: a running container keeps seeing the old file until it is
recreated.

```sh
openssl rand -hex 32 > deploy/secrets/operator_api_keys.new
chmod 444 deploy/secrets/operator_api_keys.new
mv -f deploy/secrets/operator_api_keys.new deploy/secrets/operator_api_keys
$COMPOSE up -d --force-recreate api-coordinator fanout-worker
```

Rotating `jwt_secret` invalidates every device token: devices have to
register again. Rotating the operator key means telling the operators the new
one.

**Back up `deploy/secrets/` as well** (a password manager is enough). It is
not part of the database dumps, and without the original `jwt_secret` every
device token stops working after a restore.

**A missing file is dangerous, not just inconvenient.** If a secret file does
not exist when the stack starts, Compose only prints a warning, Docker creates
an empty *directory* at that path (as root on a Linux server), and the service
then fails with `cannot read '/run/secrets/...': Is a directory`.
`deploy/deploy.sh` refuses to start when any of the six files is missing,
empty or a directory.

**A server set up before Grafana was added** has five files: create the
sixth once before the next deploy, then make it readable like the others:

```sh
(umask 077; openssl rand -hex 24 > deploy/secrets/grafana_admin_password)
chmod 444 deploy/secrets/grafana_admin_password
```
 If you find a directory there, remove it
(`sudo rm -r deploy/secrets/jwt_secret`) and create the file.

**The database password** is two files that must agree: `postgres_password`
(the password alone; Postgres, the backup service and the Postgres exporter
read it) and `database_url` (the same password inside the connection URL
`postgres://pulsegrid:PASSWORD@postgres:5432/pulsegrid`; the coordinator
reads it). The password may contain letters and digits only, on one line: a
space, a Windows line ending or a byte-order mark would silently become part
of it. `deploy/deploy.sh` refuses to start when the two files disagree or the
password has other characters. The worker does not use Postgres.

One exception to "not in the environment": `backup.sh` and `restore.sh` read
the password file and hand the value to `pg_dump` and `psql` as `PGPASSWORD`,
because libpq has no password-file setting that a Docker secret can satisfy
(its `.pgpass` file must be mode 0600 and owned by the user). So the value
exists in those short-lived processes, but not in the container's
configuration.

Postgres reads `postgres_password` only when the `pgdata` volume is first
created. Changing the file afterwards does not change the database's
password: to rotate it, change it in Postgres first, then in both files, then
recreate the services that use it. Do the steps without a long pause: from the
`ALTER USER` until the recreate, the coordinator and the backup service still
try the old password.

```sh
new=$(openssl rand -hex 24)
printf "ALTER USER pulsegrid PASSWORD '%s';\n" "$new" |
  $COMPOSE exec -T postgres psql -U pulsegrid -d postgres
printf '%s\n' "$new" > deploy/secrets/postgres_password.new
printf 'postgres://pulsegrid:%s@postgres:5432/pulsegrid\n' "$new" > deploy/secrets/database_url.new
chmod 444 deploy/secrets/postgres_password.new deploy/secrets/database_url.new
mv -f deploy/secrets/postgres_password.new deploy/secrets/postgres_password
mv -f deploy/secrets/database_url.new deploy/secrets/database_url
unset new
$COMPOSE up -d --force-recreate api-coordinator backup postgres-exporter
```

## Device enrolment

New devices need an enrolment key (`DEVICE_ENROLMENT` defaults to `key`
here). An admin makes one per batch of devices with
`POST /admin/enrolment-keys`, gives it a limit and an expiry, and builds it
into the app or hands it to whoever installs it. The key is shown only in
the answer that made it. If one leaks, revoke it with
`{"revoke_devices": true}` to cut off the devices it registered too. Set
`DEVICE_ENROLMENT=open` in `.env.docker` to let anyone register instead. See
[docs/api.md](../docs/api.md#enrolment-keys).

## Check that it is closed and working

From another machine (replace the names):

```sh
curl -i https://api.example.com/health         # 200
curl -i http://api.example.com/health          # a redirect to https
curl -i https://api.example.com/metrics        # 404 (hidden at the edge)
curl -i https://api.example.com/ready          # 404
curl -i https://ws.example.com/admin/presence/x # 404
curl -i https://ws.example.com/metrics         # 404
nc -vz api.example.com 8090                    # must fail: not published
nc -vz api.example.com 5435                    # must fail
nc -vz api.example.com 6379                    # must fail
nc -vz api.example.com 4222                    # must fail
nc -vz api.example.com 9090                    # must fail (Prometheus: server loopback only)
nc -vz api.example.com 9093                    # must fail (Alertmanager: server loopback only)
```

Open `https://api.example.com/dashboard`, paste an operator key and press
Connect.

## End-to-end proof (devices, alerts, WebSockets over TLS)

From any machine with the repository and Rust installed, using a real
domain (the load generator trusts public certificates only). Keep it small:
production rate limits are on, so a big burst is throttled by design.

Registration needs an enrolment key in production (`DEVICE_ENROLMENT=key`),
so make one for the test first, limited to the devices it will register, and
revoke it afterwards (with an admin key):

```sh
curl -s https://api.example.com/admin/enrolment-keys \
    -H "X-API-Key: <an admin key>" -H "Content-Type: application/json" \
    -d '{"name":"end-to-end proof","max_devices":8,"expires_in_seconds":3600}'
# The answer's "key" is shown only once.

cargo run --release -p loadgen -- --coordinator https://api.example.com \
    --operator-key "<one of OPERATOR_API_KEYS>" --enrolment-key "<the pgek_ key>" \
    --devices 8 --alerts 3 --interval-ms 1000
```

You want every device connected and every delivery counted. This exercises
registration, tickets, the `wss://ws.example.com` connection (the address the
coordinator hands out comes from `WORKER_PUBLIC_URL`, which the overlay sets
from `WS_DOMAIN`), an alert, and the delivery report, all through Caddy.

## Monitoring and alerts

Prometheus scrapes the coordinator, the worker, the backup service and three
infrastructure exporters (the host's disk and memory, Postgres, Redis) every
15 seconds and keeps 30 days of history. Alertmanager groups the alerts and sends them to
Telegram. Grafana shows the **PulseGrid** dashboard: delivery lag, dispatch
and fan-out time, delivered and dropped alerts by shard, connections by shard,
replays, HTTP traffic by route, CPU and memory of each process, and the
running version and commit. All three web pages are reachable only from the
server itself; from your own machine use an SSH tunnel and open
`http://localhost:9090` (Prometheus: Alerts and Targets pages),
`http://localhost:9093` (Alertmanager) and `http://localhost:3000` (Grafana:
user `admin`, password in `deploy/secrets/grafana_admin_password`):

```sh
ssh -L 9090:localhost:9090 -L 9093:localhost:9093 -L 3000:localhost:3000 <user>@<server>
```

The dashboard is provisioned from `deploy/grafana/dashboards/pulsegrid.json`
and cannot be saved from the UI. To change it, edit it in Grafana, export it
as JSON (Export → Export as JSON, with "Export the dashboard to use in another
instance" off), replace the file and commit it. A test in CI
(`tests/metrics_contract_test.rs`) fails if the dashboard or an alert rule
uses a PulseGrid metric that the services do not export.

**Set-up (once):**

1. In Telegram, talk to @BotFather, create a bot and keep its token.
2. Send any message to your new bot, then open
   `https://api.telegram.org/bot<TOKEN>/getUpdates` in a browser and read
   the number after `"chat":{"id":`.
3. Put that number in `chat_id` in `deploy/alertmanager/alertmanager.yml`
   (it is not a secret; commit it).
4. Put the token, and nothing else, in `deploy/secrets/telegram_bot_token`
   (permissions: see "Secrets" below). The directory is git-ignored; never
   commit it.

**Prove the whole path works** (rules, Alertmanager, Telegram) by raising a
test alert; the message arrives after about 30 seconds:

```sh
$COMPOSE exec alertmanager amtool alert add TestAlert severity=warning \
    --annotation=summary="Test alert" --alertmanager.url=http://localhost:9093
```

**What alerts, and what to do:**

| Alert | Severity | Meaning |
|---|---|---|
| CoordinatorDown, WorkerDown | critical | A service cannot be scraped for 2 minutes. Check `$COMPOSE ps` and its logs. |
| ServiceRestartingRepeatedly | critical | The coordinator or the worker started more than twice in 30 minutes: probably a crash loop, which the Down alerts can miss because each restart is quick. Read its log. |
| ShardLeaseLost | critical | A worker no longer owns every shard it should (Redis trouble, or another worker took one). |
| NoShardSubscriptions | critical | A worker listens to no shard, so it receives no alerts. Check NATS. |
| AlertPublishFailures, PartialAlertDispatch | critical | Some alert did not reach some shard: areas missed an alert. Check NATS (JetStream). |
| DevicesDroppingAlerts | warning | Devices are too slow to take alerts (queue full). |
| InvalidAlertMessages | warning | The worker cannot parse alerts: usually a coordinator/worker version mismatch. |
| ReplayFailures | warning | Reading missed alerts for reconnecting devices fails and is being retried. Check NATS and Redis. |
| SlowAlertDispatch, SlowBroadcast | warning | p99 latency is high for 10 minutes. |
| SlowHttpResponses | warning | p99 response time of one route (named in the alert) is over 2 s for 10 minutes. |
| AlertDeliveryLagHigh | warning | p99 time from an alert's creation to its queueing on a worker is over 2 s for 10 minutes. The two alerts above show which step is slow; a large constant lag can also be clock drift between hosts. |
| SlowReplay | warning | p99 replay time for reconnecting devices is over 10 s for 15 minutes. Check NATS and Redis. |
| HotShard | warning | One shard has held more than half of over 1,000 connections for 30 minutes. A shard is served by one worker, so give it a worker of its own. |
| HighServerErrorRate | warning | More than 5% of the coordinator's HTTP responses were 5xx for 5 minutes. |
| WebSocketRejectSpike | warning | Over 100 refused WebSocket connections in 10 minutes. |
| BackupMissing, BackupFailing | critical | No verified dump for 1.5 intervals, or every attempt for 30 minutes failed. |
| OffsiteBackupMissing | critical | Off-server copies are enabled but the last successful one is over 1.5 intervals old. |
| BackupServiceDown | critical | The backup container cannot be reached, so nothing is being backed up. |
| OperatorKeyExpiringSoon | warning | Every key of one operator expires within 14 days. Add a new key under the same name and move the operator to it. |
| OperatorKeysExpired | warning | Every key of one operator has expired, so their requests are refused. Give them a new key or remove the name. |
| HostDiskSpaceLow, HostDiskFillingUp | warning | Under 15% of the server's disk is free, or at the current rate it will be full within a day. |
| HostDiskSpaceCritical | critical | Under 5% free: Postgres, the backups and the logs are about to fail. Free space now. |
| HostDiskMetricsMissing | warning | node-exporter answers but reports no filesystem at `/` or `/var/lib`, so the disk space alerts have no data. Look at the mountpoints it reports and adjust the selector in `alerts.yml`. |
| HostMemoryLow | warning | Under 10% of the server's memory has been available for 10 minutes. |
| PostgresDown, RedisDown | critical | The exporter cannot reach the database or Redis. |
| PostgresConnectionsHigh | warning | More than 80 connections are open (Postgres allows 100 by default). |
| ExporterDown | warning | An exporter is not answering, so the alerts that depend on it cannot fire. |

Critical alerts repeat every hour until fixed, warnings every four hours.

**Check that every rule has data.** A rule on a metric that does not exist
never fires and never complains. For PulseGrid's own metrics CI checks this
on every change. For the exporters it cannot: after the first start, and
after changing an exporter version, ask Prometheus whether each metric the
infrastructure rules use exists:

```sh
for m in node_filesystem_avail_bytes node_filesystem_size_bytes \
         node_memory_MemAvailable_bytes node_memory_MemTotal_bytes \
         pg_up pg_stat_database_numbackends redis_up; do
  printf '%-34s ' "$m"
  $COMPOSE exec -T prometheus wget -qO- "http://localhost:9090/api/v1/query?query=count($m)" |
    grep -q '"result":\[\]' && echo MISSING || echo ok
done
# the disk rules look at the filesystem mounted at / (a server) or at
# /var/lib (Docker Desktop); at least one of them must exist:
$COMPOSE exec -T prometheus wget -qO- \
  'http://localhost:9090/api/v1/query?query=count(node_filesystem_avail_bytes%7Bmountpoint%3D~%22%2F%7C%2Fvar%2Flib%22%7D)'
```

Every line should say `ok`, and the last command should show a `"value"`, not
an empty `"result":[]`. If one says `MISSING`, that exporter's metric is named
differently in your version: look at its list with the exporter's own
`/metrics` page and correct the rule. If the disk metrics exist but on
other mountpoints, `HostDiskMetricsMissing` fires after ten minutes:
adjust the `mountpoint` selector of the three disk rules in `alerts.yml`.

**Changing the rules:** edit `deploy/prometheus/alerts.yml`, add or adjust a
case in `alerts_test.yml` next to it, and run the tests before deploying
(no installation needed beyond Docker):

```sh
docker run --rm -v "$PWD/deploy/prometheus:/p" --entrypoint promtool \
    prom/prometheus:v3.16.0 test rules /p/alerts_test.yml
```

Then `$COMPOSE restart prometheus`.

## Backups

The `backup` service dumps the database every 24 hours, checks that the dump
can be read back, keeps it in `./backups` on the server (the `BACKUP_DIR`
setting) and deletes dumps older than 14 days, but never the newest three.
Files are named `pulsegrid-<UTC time>.dump`. Restarting the stack or
deploying does not cause an extra dump. Prometheus watches it: alerts fire if
dumps stop, fail, or stop reaching the off-server copy. The service serves
its metrics with a tiny web server (it installs `busybox-extras` when the
image lacks one, so it needs internet access at start); if that cannot
start, backups carry on and `BackupServiceDown` fires.

**What is in a backup, and what is not**

- In: the Postgres database, i.e. registered devices with their locations and
  the alert history.
- Not in it: **`.env.docker`** and **`deploy/secrets/`**, which hold the
  settings and the secrets. Keep a copy in a password manager. Without the
  original `jwt_secret`, every device token stops working and devices have
  to register again.
- Not backed up on purpose: Redis (tickets, shard leases, presence,
  acknowledgement cursors) rebuilds itself, and a lost cursor can only make a
  reconnecting device see a few alerts again. The NATS alert stream holds one
  hour by design. Caddy's certificates are re-issued automatically.

**Without an off-server copy a dead server takes the backups with it.** Set
one up as soon as the stack runs:

1. Define a storage remote with `rclone config` on any machine (S3,
   Backblaze B2, SFTP, Google Drive, ...). Then add a second remote of type
   `crypt` on top of it. The dumps contain device locations, and `crypt`
   encrypts them before they leave the server. Keep the crypt password
   somewhere other than the server: without it the copies cannot be read.
2. Copy the resulting file to `deploy/rclone/rclone.conf` on the server
   (`chmod 600`; it is git-ignored).
3. In `.env.docker` set `BACKUP_OFFSITE_REMOTE=<crypt remote>:pulsegrid`, then
   `$COMPOSE up -d backup`. The container installs rclone when it starts, so
   it needs internet access. Dumps are copied (never synced, so wiping the
   server cannot wipe the copies) and remote dumps older than 60 days
   (`OFFSITE_KEEP_DAYS`) are deleted.

**A dump right now** (for example before a risky update):

```sh
$COMPOSE run --rm --no-deps -e BACKUP_RUN_ONCE=1 backup
```

**Restore drill: do it once now, then every few months.** A backup you have
never restored is a hope, not a backup. This restores into a scratch database
and prints a row count for every table, without touching live data:

```sh
ls -lt backups | head -3                    # pick a file
$COMPOSE run --rm --no-deps --entrypoint /bin/sh backup \
    /backup/restore.sh /backups/pulsegrid-<time>.dump
$COMPOSE exec postgres psql -U pulsegrid -d pulsegrid -Atc "select count(*) from devices"
$COMPOSE exec postgres psql -U pulsegrid -d postgres -c "DROP DATABASE pulsegrid_restore_test"
```

The counts should match the live database, give or take what changed since
the dump was made.

**Disaster recovery** (a new server, or the live database is damaged):

1. On a new server, follow "First start" with the **same** `.env.docker` and
   the **same** `deploy/secrets/jwt_secret` (a new database password is
   fine: the dump does not contain it), but only start the database:
   `$COMPOSE up -d postgres`.
2. Put the dump in `./backups` (from the off-server copy: `rclone copy
   <remote>:pulsegrid ./backups --include 'pulsegrid-*.dump'`, using the
   crypt remote).
3. Stop anything using the database: `$COMPOSE stop api-coordinator fanout-worker`.
4. Replace the live database. This deletes what is in it:

   ```sh
   $COMPOSE run --rm --no-deps -e RESTORE_CONFIRM=yes --entrypoint /bin/sh backup \
       /backup/restore.sh /backups/pulsegrid-<time>.dump pulsegrid
   ```

5. Start everything: `$COMPOSE up -d --no-build`.

You lose at most the interval since the last dump (24 hours by default;
lower `BACKUP_INTERVAL_HOURS` to shorten that).

## Messages in the logs that are harmless

- Caddy: `failed to sufficiently increase receive buffer size`. HTTP/3 would
  like a larger UDP buffer. On a Linux host,
  `sysctl -w net.core.rmem_max=7500000 net.core.wmem_max=7500000` removes it;
  HTTP/1.1 and HTTP/2 are unaffected either way.
- Caddy: `certutil is not available`. Caddy tries to install its local
  certificate authority into the container's trust store; irrelevant in
  production, where certificates come from Let's Encrypt.
- Compose: `Found orphan containers`. Left over from another overlay (for
  example the benchmark's workers). Add `--remove-orphans` to `up` once.

## Trying it on your own machine first

Set `API_DOMAIN=localhost`, `WS_DOMAIN=ws.localhost` and any `ACME_EMAIL` in
your shell, and create a dummy `deploy/secrets/telegram_bot_token` (any
text; no alert is sent unless one fires) and the four other secret files
(see "Secrets"). For `postgres_password`, and the password inside
`database_url`, use the password your existing `pgdata` volume was created
with: `pulsegrid` for the development volume. Then
either log in and `pull` as above, or build the image on your machine with
`$COMPOSE up -d --build` (slow the first time). Wait about 20 seconds before
testing. Caddy signs `localhost` with its own certificate authority, so
browsers warn and curl needs `-k`. Stop the benchmark and any `cargo run`
processes first: ports 80 and 443 must be free. Expected: `/health` answers
200, `/metrics` and `/ready` answer 404 on both names, and plain HTTP
redirects to HTTPS.

## Updating and rolling back

One command, run on the server (from any directory):

```sh
deploy/deploy.sh --git-pull --version sha-<short commit>
```

Take the tag from the repository's Packages on GitHub, or from the CI run of
the commit you want. Without `--version` it redeploys the version already in
`.env.docker`. The script does these steps in order and stops at the first
problem:

1. checks the settings (it names a missing one, never prints a value) and
   validates the Compose files;
2. takes a database backup (skipped on a first deploy, when nothing runs);
3. pulls the new image **before** touching anything running, so a wrong tag
   or a registry problem changes nothing and costs no downtime;
4. records the version in `.env.docker` and restarts;
5. waits until the coordinator and the worker answer `/ready`;
6. checks from the outside that `/health` answers and `/metrics` is hidden;
7. if step 5 fails, puts the previous version back and checks that again.

| Exit code | Meaning |
|---|---|
| 0 | Deployed, healthy, public checks passed. |
| 1 | Failed. Either nothing was changed, or the new version was unhealthy and the previous one is running again (the message says which). |
| 2 | Deployed and healthy, but a public check failed (for example `/metrics` reachable from outside, or DNS and certificates not working). The script first waits up to 90 seconds for HTTPS (`DEPLOY_PUBLIC_TIMEOUT`), because Caddy needs a moment to obtain certificates after a start. Look at it now. |
| 3 | The new version was unhealthy and the automatic rollback was unhealthy too. Fix by hand: `$COMPOSE ps`, `$COMPOSE logs`. |

Other options: `--rollback` (go back to the version before the last deploy;
it is remembered in `.deploy-state`), `--no-backup`, and `--dry-run` (print
the plan, change nothing). `deploy/deploy.sh --help` lists them.

Volumes (`pgdata`, `natsdata`, `redisdata`, `caddy_data`, `promdata`)
survive all of this. Do not run `$COMPOSE down -v`: it deletes the data,
including the certificates.

A database migration that has already run is not undone by an older image.
The older image still starts (it ignores migrations it does not know, which is
safe because migrations only add), but before rolling back across a release
that added a migration, check what it changed; the backup the script took
first is your way back.

CI checks all of these deployment files on every push (job "Deployment
files"): shell scripts with shellcheck, the deploy script against a fake
Docker, the Compose files, the Caddyfile, the Prometheus config, the alert
rules and their tests, and the Alertmanager config.

## What this does not give you

- **High availability.** Each data store runs once; a server or disk failure
  is downtime and can be data loss.
- **Point-in-time recovery.** Backups are daily dumps; up to a day of
  changes can be lost. Continuous archiving of the database log is not set up.
- **An off-server copy by default.** It is optional and off until you
  configure it (see "Backups"); until then the dumps live on the same
  server and disk as the data.
- **Monitoring of NATS and Caddy.** The host's disk and memory, Postgres and
  Redis are monitored through exporters; NATS and Caddy have none, so a
  failing NATS shows up only through the application alerts (publish
  failures, no shard subscriptions). There is also no "heartbeat" from
  outside: if the whole server dies, nothing is left to send the alert.
- **Authentication on Redis and NATS.** They are safe only because they are
  not published; anything else on the Compose network can reach them.
- **An operator IP allow-list.** The alert and dashboard endpoints are open
  to the internet and protected by the operator key and rate limits. Add a
  `remote_ip` matcher in `deploy/Caddyfile` if operators have fixed
  addresses.
- **Rescanning of published images.** CI audits the Rust dependencies
  (`cargo audit`, on every change to `Cargo.lock` and weekly) and scans each
  image with Trivy before publishing it: a fixable HIGH or CRITICAL finding
  stops the publish. An image that is already published is not scanned
  again, so a new advisory reaches it only when a newer build is deployed.
- **Host hardening:** SSH keys only, automatic security updates and the
  firewall are the server's job, not this repository's.
