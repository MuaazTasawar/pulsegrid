use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use deadpool_redis::redis::{self, AsyncCommands};
use deadpool_redis::{Config, Runtime};
use domain::device::Location;
use domain::AppError;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const PRESENCE_TTL_SECONDS: u64 = 60;

/// The default Sentinel port, when an address in a `redis+sentinel://` URL
/// has none.
const SENTINEL_PORT: u16 = 26379;

/// Connection failures, a server that has become a replica (`READONLY`),
/// and an exhausted pool are temporary: the caller may retry, so they are
/// "service unavailable". Anything else is a plain cache error.
fn cache_err<E: std::fmt::Display>(e: E) -> AppError {
    AppError::Cache(e.to_string())
}

fn is_transient(e: &redis::RedisError) -> bool {
    e.is_io_error()
        || e.is_connection_dropped()
        || e.is_connection_refusal()
        || e.is_timeout()
        || e.code() == Some("READONLY")
        || e.code() == Some("LOADING")
        || e.code() == Some("MASTERDOWN")
}

fn redis_err(e: redis::RedisError) -> AppError {
    if is_transient(&e) {
        AppError::ServiceUnavailable(format!("redis: {e}"))
    } else {
        AppError::Cache(e.to_string())
    }
}

/// Where Redis is: one server, or a master found through Sentinel.
///
/// `REDIS_URL` chooses: `redis://...` (or `rediss://...`) is one server;
/// `redis+sentinel://[user:password@]host:port,host:port/<master>[/<db>]`
/// asks those Sentinels for the current master of `<master>`, and asks
/// again whenever a new connection is made, so after a failover new
/// connections go to the new master. The password is the master's; the
/// Sentinels themselves are reached without one.
#[derive(Clone)]
pub enum Pool {
    Single(deadpool_redis::Pool),
    Sentinel(deadpool_redis::sentinel::Pool),
}

enum Inner {
    Single(deadpool_redis::Connection),
    Sentinel(deadpool_redis::sentinel::Connection),
}

/// A pooled connection. One that failed in a way that says the server is
/// gone or is no longer the master is not given back to the pool when it is
/// dropped, so the next caller gets a fresh connection (to the new master).
pub struct Connection {
    inner: Option<Inner>,
    broken: bool,
}

impl Connection {
    fn note(&mut self, e: &redis::RedisError) {
        if is_transient(e) {
            self.broken = true;
        }
    }

    fn inner(&mut self) -> &mut Inner {
        self.inner.as_mut().expect("connection used after drop")
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if self.broken {
            // Taking the connection out of its pool object and dropping it
            // closes it instead of recycling it.
            match self.inner.take() {
                Some(Inner::Single(c)) => drop(deadpool_redis::Connection::take(c)),
                Some(Inner::Sentinel(c)) => drop(deadpool_redis::sentinel::Connection::take(c)),
                None => {}
            }
        }
    }
}

impl redis::aio::ConnectionLike for Connection {
    fn req_packed_command<'a>(
        &'a mut self,
        cmd: &'a redis::Cmd,
    ) -> redis::RedisFuture<'a, redis::Value> {
        Box::pin(async move {
            let result = match self.inner() {
                Inner::Single(c) => c.req_packed_command(cmd).await,
                Inner::Sentinel(c) => c.req_packed_command(cmd).await,
            };
            if let Err(e) = &result {
                self.note(e);
            }
            result
        })
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> redis::RedisFuture<'a, Vec<redis::Value>> {
        Box::pin(async move {
            let result = match self.inner() {
                Inner::Single(c) => c.req_packed_commands(pipeline, offset, count).await,
                Inner::Sentinel(c) => c.req_packed_commands(pipeline, offset, count).await,
            };
            if let Err(e) = &result {
                self.note(e);
            }
            result
        })
    }

    fn get_db(&self) -> i64 {
        match self.inner.as_ref() {
            Some(Inner::Single(c)) => c.get_db(),
            Some(Inner::Sentinel(c)) => c.get_db(),
            None => 0,
        }
    }
}

/// A parsed `redis+sentinel://` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentinelTarget {
    pub sentinels: Vec<(String, u16)>,
    pub master: String,
    pub db: i64,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// `None` when the URL is not a `redis+sentinel://` URL.
pub fn parse_sentinel_url(url: &str) -> Option<Result<SentinelTarget, AppError>> {
    let rest = url.strip_prefix("redis+sentinel://")?;
    Some(parse_sentinel_rest(rest))
}

fn parse_sentinel_rest(rest: &str) -> Result<SentinelTarget, AppError> {
    let bad = |why: &str| {
        AppError::Config(format!(
            "REDIS_URL: {why}; expected redis+sentinel://[user:password@]host:port[,host:port...]/<master>[/<db>]"
        ))
    };
    let (authority, path) = rest.split_once('/').ok_or_else(|| bad("no master name"))?;
    let (credentials, hosts) = match authority.rsplit_once('@') {
        Some((c, h)) => (Some(c), h),
        None => (None, authority),
    };
    let decode = |s: &str| {
        urlencoding_decode(s)
            .ok_or_else(|| bad("the user name or password is not valid percent-encoding"))
    };
    let (username, password) = match credentials {
        None => (None, None),
        Some(c) => match c.split_once(':') {
            Some((u, p)) => (
                Some(decode(u)?).filter(|u| !u.is_empty()),
                Some(decode(p)?).filter(|p| !p.is_empty()),
            ),
            None => (Some(decode(c)?).filter(|u| !u.is_empty()), None),
        },
    };
    let mut sentinels = Vec::new();
    for host in hosts.split(',').map(str::trim) {
        if host.is_empty() {
            return Err(bad("an empty Sentinel address"));
        }
        let (name, port) = match host.rsplit_once(':') {
            Some((name, port)) => (
                name,
                port.parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| bad("a Sentinel port is not a number"))?,
            ),
            None => (host, SENTINEL_PORT),
        };
        if name.is_empty() {
            return Err(bad("a Sentinel address has no host"));
        }
        sentinels.push((name.to_string(), port));
    }
    let mut parts = path.split('/');
    let master = parts.next().unwrap_or_default();
    if master.is_empty() {
        return Err(bad("no master name"));
    }
    let db = match parts.next() {
        None | Some("") => 0,
        Some(db) => db
            .parse::<i64>()
            .ok()
            .filter(|d| *d >= 0)
            .ok_or_else(|| bad("the database is not a number"))?,
    };
    if parts.next().is_some() {
        return Err(bad("too many path parts"));
    }
    Ok(SentinelTarget {
        sentinels,
        master: master.to_string(),
        db,
        username,
        password,
    })
}

/// Percent-decoding for the credentials part of a URL.
fn urlencoding_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A redacted description of where Redis is, for logs.
pub fn describe(redis_url: &str) -> String {
    match parse_sentinel_url(redis_url) {
        Some(Ok(t)) => format!(
            "master {:?} through {} Sentinel(s)",
            t.master,
            t.sentinels.len()
        ),
        Some(Err(_)) => "an invalid Sentinel URL".into(),
        None => "one server".into(),
    }
}

async fn conn(pool: &Pool) -> Result<Connection, AppError> {
    let pool_err = |e: String| AppError::ServiceUnavailable(format!("redis: {e}"));
    let inner = match pool {
        Pool::Single(p) => Inner::Single(p.get().await.map_err(|e| pool_err(e.to_string()))?),
        Pool::Sentinel(p) => Inner::Sentinel(p.get().await.map_err(|e| pool_err(e.to_string()))?),
    };
    Ok(Connection {
        inner: Some(inner),
        broken: false,
    })
}

/// Runs a Lua script atomically on the server (plain EVAL, one key).
async fn eval<T: redis::FromRedisValue>(
    pool: &Pool,
    script: &str,
    key: String,
    args: &[String],
) -> Result<T, AppError> {
    let mut c = conn(pool).await?;
    let mut cmd = redis::cmd("EVAL");
    cmd.arg(script).arg(1).arg(key);
    for a in args {
        cmd.arg(a);
    }
    cmd.query_async(&mut c).await.map_err(redis_err)
}

pub fn build_pool(redis_url: &str) -> Result<Pool, AppError> {
    match parse_sentinel_url(redis_url) {
        None => Config::from_url(redis_url)
            .create_pool(Some(Runtime::Tokio1))
            .map(Pool::Single)
            .map_err(cache_err),
        Some(target) => {
            let target = target?;
            use deadpool_redis::sentinel;
            let urls: Vec<String> = target
                .sentinels
                .iter()
                .map(|(host, port)| format!("redis://{host}:{port}"))
                .collect();
            let node = sentinel::SentinelNodeConnectionInfo {
                tls_mode: None,
                redis_connection_info: Some(deadpool_redis::RedisConnectionInfo {
                    db: target.db,
                    username: target.username,
                    password: target.password,
                    ..Default::default()
                }),
            };
            sentinel::Config::from_urls(urls, target.master, sentinel::SentinelServerType::Master)
                .with_node_connection_info(Some(node))
                .create_pool(Some(Runtime::Tokio1))
                .map(Pool::Sentinel)
                .map_err(cache_err)
        }
    }
}

/// Cheap liveness probe used by the readiness endpoints (2 s budget).
pub async fn ping(pool: &Pool) -> Result<(), AppError> {
    ping_with_timeout(pool, Duration::from_secs(2)).await
}

/// Like `ping`, with a caller-chosen budget.
pub async fn ping_with_timeout(pool: &Pool, timeout: Duration) -> Result<(), AppError> {
    let probe = async {
        let mut c = conn(pool).await?;
        let _: String = redis::cmd("PING")
            .query_async(&mut c)
            .await
            .map_err(redis_err)?;
        Ok::<(), AppError>(())
    };
    tokio::time::timeout(timeout, probe)
        .await
        .map_err(|_| AppError::Cache("redis ping timed out".into()))?
}

/// One try to reach Redis while a service starts (see [`crate::startup`]). A
/// refused login is told apart from a server that is not there yet.
pub(crate) async fn startup_ping(
    pool: &Pool,
    timeout: Duration,
) -> Result<(), crate::startup::Failure> {
    use crate::startup::Failure;

    let pool_failure = |e: deadpool_redis::PoolError| match &e {
        deadpool_redis::PoolError::Backend(cause)
            if cause.kind() == redis::ErrorKind::AuthenticationFailed =>
        {
            Failure::Fatal(AppError::Config(format!(
                "redis refused the login in REDIS_URL: {cause}"
            )))
        }
        _ => Failure::NotReady(AppError::ServiceUnavailable(format!("redis: {e}"))),
    };
    let probe = async {
        let inner = match pool {
            Pool::Single(p) => Inner::Single(p.get().await.map_err(pool_failure)?),
            Pool::Sentinel(p) => Inner::Sentinel(p.get().await.map_err(pool_failure)?),
        };
        let mut c = Connection {
            inner: Some(inner),
            broken: false,
        };
        let answer: Result<String, _> = redis::cmd("PING").query_async(&mut c).await;
        answer.map(|_| ()).map_err(|e| {
            if is_transient(&e) {
                Failure::NotReady(redis_err(e))
            } else {
                Failure::Fatal(redis_err(e))
            }
        })
    };
    tokio::time::timeout(timeout, probe)
        .await
        .unwrap_or_else(|_| {
            Err(Failure::NotReady(AppError::ServiceUnavailable(
                "redis did not answer in time".into(),
            )))
        })
}

// ---------------------------------------------------------------------
// Presence: which worker instance currently holds a device's socket.
// ---------------------------------------------------------------------

#[derive(Clone)]
pub struct PresenceRegistry {
    pool: Pool,
}

impl PresenceRegistry {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn key(device_id: &str) -> String {
        format!("presence:{device_id}")
    }

    pub async fn register(
        &self,
        device_id: &str,
        worker_instance_id: &str,
    ) -> Result<(), AppError> {
        let mut conn = conn(&self.pool).await?;
        conn.set_ex::<_, _, ()>(
            Self::key(device_id),
            worker_instance_id,
            PRESENCE_TTL_SECONDS,
        )
        .await
        .map_err(redis_err)?;
        Ok(())
    }

    pub async fn heartbeat(&self, device_id: &str) -> Result<(), AppError> {
        let mut conn = conn(&self.pool).await?;
        conn.expire::<_, ()>(Self::key(device_id), PRESENCE_TTL_SECONDS as i64)
            .await
            .map_err(redis_err)?;
        Ok(())
    }

    pub async fn lookup(&self, device_id: &str) -> Result<Option<String>, AppError> {
        let mut conn = conn(&self.pool).await?;
        let worker_id: Option<String> = conn.get(Self::key(device_id)).await.map_err(redis_err)?;
        Ok(worker_id)
    }

    pub async fn deregister(&self, device_id: &str) -> Result<(), AppError> {
        let mut conn = conn(&self.pool).await?;
        conn.del::<_, ()>(Self::key(device_id))
            .await
            .map_err(redis_err)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------
// Shard registry: shard prefix -> the worker that owns it (with a lease).
// ---------------------------------------------------------------------

/// Claims the key for `ARGV[1]` (the worker URL) or refreshes its TTL if
/// that worker already holds it. Returns 1 on success, 0 if a different
/// worker holds a live lease. One atomic step, so two workers can never
/// both believe they own a shard.
const CLAIM_LUA: &str = r#"
local cur = redis.call('GET', KEYS[1])
if not cur then
  redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[2])
  return 1
elseif cur == ARGV[1] then
  redis.call('EXPIRE', KEYS[1], ARGV[2])
  return 1
end
return 0
"#;

/// Deletes the key only if it still holds `ARGV[1]`, so a worker that lost
/// its lease can never delete the new owner's entry.
const RELEASE_LUA: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
"#;

/// Dashboard sign-in through an OpenID Connect provider: sign-ins in
/// progress, sessions, and the generation that signs everyone out.
///
/// Session keys are the SHA-256 of the cookie value (computed by the
/// caller), so the cookies themselves are never stored.
#[derive(Clone)]
pub struct SsoStore {
    pool: Pool,
}

impl SsoStore {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    /// Keeps a started sign-in for `ttl_secs`. False if `state` exists.
    pub async fn put_login(
        &self,
        state: &str,
        value: &str,
        ttl_secs: u64,
    ) -> Result<bool, AppError> {
        let mut c = conn(&self.pool).await?;
        let set: Option<String> = redis::cmd("SET")
            .arg(format!("sso-login:{state}"))
            .arg(value)
            .arg("EX")
            .arg(ttl_secs)
            .arg("NX")
            .query_async(&mut c)
            .await
            .map_err(redis_err)?;
        Ok(set.is_some())
    }

    /// Takes a started sign-in out (once: a second call gets None).
    pub async fn take_login(&self, state: &str) -> Result<Option<String>, AppError> {
        let mut c = conn(&self.pool).await?;
        redis::cmd("GETDEL")
            .arg(format!("sso-login:{state}"))
            .query_async(&mut c)
            .await
            .map_err(redis_err)
    }

    pub async fn put_session(
        &self,
        id_hash: &str,
        value: &str,
        ttl_secs: u64,
    ) -> Result<(), AppError> {
        let mut c = conn(&self.pool).await?;
        c.set_ex::<_, _, ()>(format!("sso-session:{id_hash}"), value, ttl_secs)
            .await
            .map_err(redis_err)
    }

    pub async fn get_session(&self, id_hash: &str) -> Result<Option<String>, AppError> {
        let mut c = conn(&self.pool).await?;
        c.get(format!("sso-session:{id_hash}"))
            .await
            .map_err(redis_err)
    }

    pub async fn delete_session(&self, id_hash: &str) -> Result<(), AppError> {
        let mut c = conn(&self.pool).await?;
        c.del::<_, ()>(format!("sso-session:{id_hash}"))
            .await
            .map_err(redis_err)
    }

    fn generation_key(org: Option<&str>) -> String {
        match org {
            Some(org) => format!("sso-generation:{org}"),
            None => "sso-generation".to_owned(),
        }
    }

    /// Sessions carry the generation they were made in; one from an older
    /// generation is no longer valid. Each organisation also has its own.
    pub async fn generation(&self, org: Option<&str>) -> Result<u64, AppError> {
        let mut c = conn(&self.pool).await?;
        let g: Option<u64> = c.get(Self::generation_key(org)).await.map_err(redis_err)?;
        Ok(g.unwrap_or(0))
    }

    /// Ends every session at once, or every session of one organisation.
    /// Returns the new generation.
    pub async fn next_generation(&self, org: Option<&str>) -> Result<u64, AppError> {
        let mut c = conn(&self.pool).await?;
        c.incr(Self::generation_key(org), 1u64)
            .await
            .map_err(redis_err)
    }
}

/// Renews one member of a worker pool and returns every live member.
/// Scores are expiry times in milliseconds on the Redis server's clock, so
/// the workers' own clocks never matter. Members whose time ran out are
/// removed first. KEYS[1] = the pool's set, ARGV = member, ttl in ms.
const POOL_HEARTBEAT_LUA: &str = r#"
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now)
redis.call('ZADD', KEYS[1], now + tonumber(ARGV[2]), ARGV[1])
redis.call('PEXPIRE', KEYS[1], tonumber(ARGV[2]) * 10)
return redis.call('ZRANGE', KEYS[1], 0, -1)
"#;

/// The members of a pool of workers that share their shards out among
/// themselves (`FANOUT_WORKER_SHARD_POOL`). A member is a worker's public
/// URL; it stays in the set while the worker keeps calling `heartbeat`.
#[derive(Clone)]
pub struct WorkerPoolRegistry {
    pool: Pool,
}

impl WorkerPoolRegistry {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn key(pool_name: &str) -> String {
        format!("worker-pool:{pool_name}:members")
    }

    /// Keeps `member` in the pool for another `ttl_secs` and returns the
    /// live members, sorted, so every worker sees the same list.
    pub async fn heartbeat(
        &self,
        pool_name: &str,
        member: &str,
        ttl_secs: u64,
    ) -> Result<Vec<String>, AppError> {
        let mut members: Vec<String> = eval(
            &self.pool,
            POOL_HEARTBEAT_LUA,
            Self::key(pool_name),
            &[member.to_string(), (ttl_secs * 1000).to_string()],
        )
        .await?;
        members.sort();
        Ok(members)
    }

    /// Takes `member` out of the pool at once (a graceful shutdown), so the
    /// others take its shards without waiting for it to expire.
    pub async fn leave(&self, pool_name: &str, member: &str) -> Result<(), AppError> {
        let mut c = conn(&self.pool).await?;
        c.zrem::<_, _, ()>(Self::key(pool_name), member)
            .await
            .map_err(redis_err)?;
        Ok(())
    }
}

/// Maps a geohash shard prefix to the base WebSocket URL of the
/// fanout-worker instance that currently owns it. Ownership is a lease:
/// the owner refreshes it periodically (`claim_shard`) and releases it on
/// shutdown, so a crashed worker's entry expires on its own instead of
/// sending clients to a dead host forever.
#[derive(Clone)]
pub struct ShardRegistry {
    pool: Pool,
}

impl ShardRegistry {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn key(shard_prefix: &str) -> String {
        format!("shard-worker:{shard_prefix}")
    }

    /// Legacy unconditional write without a lease (no TTL, last writer
    /// wins). Prefer `claim_shard`.
    pub async fn register_shard(
        &self,
        shard_prefix: &str,
        worker_ws_url: &str,
    ) -> Result<(), AppError> {
        let mut conn = conn(&self.pool).await?;
        conn.set::<_, _, ()>(Self::key(shard_prefix), worker_ws_url)
            .await
            .map_err(redis_err)?;
        Ok(())
    }

    pub async fn lookup_shard(&self, shard_prefix: &str) -> Result<Option<String>, AppError> {
        let mut conn = conn(&self.pool).await?;
        let url: Option<String> = conn.get(Self::key(shard_prefix)).await.map_err(redis_err)?;
        Ok(url)
    }

    /// Claims (or refreshes) the lease on a shard for `ttl_secs`.
    /// Returns `Ok(true)` when this worker holds the lease afterwards and
    /// `Ok(false)` when another live worker owns it.
    pub async fn claim_shard(
        &self,
        shard_prefix: &str,
        worker_ws_url: &str,
        ttl_secs: u64,
    ) -> Result<bool, AppError> {
        let won: i64 = eval(
            &self.pool,
            CLAIM_LUA,
            Self::key(shard_prefix),
            &[worker_ws_url.to_string(), ttl_secs.to_string()],
        )
        .await?;
        Ok(won == 1)
    }

    /// Releases the lease if (and only if) this worker still holds it.
    pub async fn release_shard(
        &self,
        shard_prefix: &str,
        worker_ws_url: &str,
    ) -> Result<bool, AppError> {
        let deleted: i64 = eval(
            &self.pool,
            RELEASE_LUA,
            Self::key(shard_prefix),
            &[worker_ws_url.to_string()],
        )
        .await?;
        Ok(deleted == 1)
    }
}

// ---------------------------------------------------------------------
// Device location: lets a worker verify where a device really is.
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceLocationRecord {
    pub lat: f64,
    pub lon: f64,
    pub shard_prefix: String,
    /// The organisation the device belongs to, so that the worker sends it
    /// that organisation's alerts and no other's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
}

impl DeviceLocationRecord {
    pub fn location(&self) -> Result<Location, AppError> {
        Location::new(self.lat, self.lon)
    }
}

/// The coordinator writes a device's location here whenever it registers or
/// moves; workers read it on connect to (a) verify the device really
/// belongs to the shard it claims and (b) deliver only to devices inside
/// the alert circle. Entries expire on their own after `ttl_secs`.
#[derive(Clone)]
pub struct DeviceLocationStore {
    pool: Pool,
}

impl DeviceLocationStore {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn key(device_id: Uuid) -> String {
        format!("device-loc:{device_id}")
    }

    pub async fn set(
        &self,
        device_id: Uuid,
        record: &DeviceLocationRecord,
        ttl_secs: u64,
    ) -> Result<(), AppError> {
        let json = serde_json::to_string(record).map_err(cache_err)?;
        let mut conn = conn(&self.pool).await?;
        conn.set_ex::<_, _, ()>(Self::key(device_id), json, ttl_secs)
            .await
            .map_err(redis_err)?;
        Ok(())
    }

    pub async fn get(&self, device_id: Uuid) -> Result<Option<DeviceLocationRecord>, AppError> {
        let mut conn = conn(&self.pool).await?;
        let raw: Option<String> = conn.get(Self::key(device_id)).await.map_err(redis_err)?;
        raw.map(|s| serde_json::from_str(&s).map_err(cache_err))
            .transpose()
    }

    pub async fn delete(&self, device_id: Uuid) -> Result<(), AppError> {
        let mut conn = conn(&self.pool).await?;
        conn.del::<_, ()>(Self::key(device_id))
            .await
            .map_err(redis_err)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------
// One-time WebSocket tickets.
// ---------------------------------------------------------------------

/// Reads and deletes the key in one atomic step. (GETDEL does the same but
/// needs Redis 6.2+; this works on every Redis that supports scripting.)
const CONSUME_LUA: &str = r#"
local v = redis.call('GET', KEYS[1])
if v then
  redis.call('DEL', KEYS[1])
end
return v
"#;

fn is_ticket_shaped(ticket: &str) -> bool {
    ticket.len() == 64 && ticket.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Short-lived, single-use tickets that replace the long-lived JWT in the
/// WebSocket URL. The coordinator issues one for an authenticated device;
/// the worker consumes it atomically (read + delete in one Lua step), so it
/// can be used once.
#[derive(Clone)]
pub struct WsTicketStore {
    pool: Pool,
}

impl WsTicketStore {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn key(ticket: &str) -> String {
        format!("ws-ticket:{ticket}")
    }

    pub async fn issue(
        &self,
        ticket: &str,
        device_id: Uuid,
        ttl_secs: u64,
    ) -> Result<(), AppError> {
        let mut conn = conn(&self.pool).await?;
        conn.set_ex::<_, _, ()>(Self::key(ticket), device_id.to_string(), ttl_secs)
            .await
            .map_err(redis_err)?;
        Ok(())
    }

    /// Returns the device the ticket was issued for and invalidates it.
    /// Malformed, unknown, expired and already-used tickets all give None.
    pub async fn consume(&self, ticket: &str) -> Result<Option<Uuid>, AppError> {
        if !is_ticket_shaped(ticket) {
            return Ok(None);
        }
        let raw: Option<String> = eval(&self.pool, CONSUME_LUA, Self::key(ticket), &[]).await?;
        Ok(raw.and_then(|s| Uuid::parse_str(&s).ok()))
    }
}

// ---------------------------------------------------------------------
// Revocation list.
// ---------------------------------------------------------------------

/// Devices whose tokens must stop working immediately (deregistered or
/// revoked by an operator). Entries only need to outlive the longest-lived
/// token, so they carry a TTL.
#[derive(Clone)]
pub struct RevocationStore {
    pool: Pool,
}

impl RevocationStore {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn key(device_id: Uuid) -> String {
        format!("revoked:{device_id}")
    }

    pub async fn revoke(&self, device_id: Uuid, ttl_secs: u64) -> Result<(), AppError> {
        let mut conn = conn(&self.pool).await?;
        conn.set_ex::<_, _, ()>(Self::key(device_id), "1", ttl_secs)
            .await
            .map_err(redis_err)?;
        Ok(())
    }

    pub async fn is_revoked(&self, device_id: Uuid) -> Result<bool, AppError> {
        let mut conn = conn(&self.pool).await?;
        let exists: bool = conn.exists(Self::key(device_id)).await.map_err(redis_err)?;
        Ok(exists)
    }
}

// ---------------------------------------------------------------------
// Live per-alert delivery statistics reported by the workers.
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ShardStats {
    pub delivered: i64,
    pub dropped: i64,
    pub filtered_out: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AlertStats {
    pub delivered: i64,
    pub dropped: i64,
    pub filtered_out: i64,
    pub per_shard: BTreeMap<String, ShardStats>,
}

/// Workers add what they actually pushed to live sockets; the coordinator
/// reads it back. This is the real delivery count, unlike the registered
/// device counts stored in Postgres.
#[derive(Clone)]
pub struct AlertStatsStore {
    pool: Pool,
}

impl AlertStatsStore {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn key(alert_id: Uuid) -> String {
        format!("alert-stats:{alert_id}")
    }

    pub async fn record(
        &self,
        alert_id: Uuid,
        shard_prefix: &str,
        delivered: u64,
        dropped: u64,
        filtered_out: u64,
        ttl_secs: u64,
    ) -> Result<(), AppError> {
        let key = Self::key(alert_id);
        let mut pipe = redis::pipe();
        pipe.atomic();
        for (field, delta) in [
            ("delivered".to_string(), delivered),
            ("dropped".to_string(), dropped),
            ("filtered_out".to_string(), filtered_out),
            (format!("delivered:{shard_prefix}"), delivered),
            (format!("dropped:{shard_prefix}"), dropped),
            (format!("filtered_out:{shard_prefix}"), filtered_out),
        ] {
            pipe.cmd("HINCRBY").arg(&key).arg(field).arg(delta).ignore();
        }
        pipe.cmd("EXPIRE").arg(&key).arg(ttl_secs).ignore();

        let mut conn = conn(&self.pool).await?;
        pipe.query_async::<()>(&mut conn).await.map_err(redis_err)?;
        Ok(())
    }

    pub async fn get(&self, alert_id: Uuid) -> Result<Option<AlertStats>, AppError> {
        let mut conn = conn(&self.pool).await?;
        let fields: HashMap<String, i64> =
            conn.hgetall(Self::key(alert_id)).await.map_err(redis_err)?;
        if fields.is_empty() {
            return Ok(None);
        }
        let mut stats = AlertStats {
            delivered: fields.get("delivered").copied().unwrap_or(0),
            dropped: fields.get("dropped").copied().unwrap_or(0),
            filtered_out: fields.get("filtered_out").copied().unwrap_or(0),
            per_shard: BTreeMap::new(),
        };
        for (field, value) in &fields {
            if let Some((kind, shard)) = field.split_once(':') {
                let entry = stats.per_shard.entry(shard.to_string()).or_default();
                match kind {
                    "delivered" => entry.delivered = *value,
                    "dropped" => entry.dropped = *value,
                    "filtered_out" => entry.filtered_out = *value,
                    _ => {}
                }
            }
        }
        Ok(Some(stats))
    }
}

// ---------------------------------------------------------------------
// Replay cursor: the newest alert a device has acknowledged.
// ---------------------------------------------------------------------

/// Sets the cursor only if the new timestamp is newer (so out-of-order acks
/// can never move it backwards). Timestamps use a fixed-width RFC 3339
/// format, so plain string comparison orders them correctly.
const ADVANCE_LUA: &str = r#"
local cur = redis.call('GET', KEYS[1])
if (not cur) or (ARGV[1] > cur) then
  redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[2])
  return 1
end
redis.call('EXPIRE', KEYS[1], ARGV[2])
return 0
"#;

fn format_cursor(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[derive(Clone)]
pub struct AckCursorStore {
    pool: Pool,
}

impl AckCursorStore {
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }

    fn key(device_id: Uuid) -> String {
        format!("last-ack:{device_id}")
    }

    /// Moves the cursor forward to `ts`. Returns whether it advanced.
    pub async fn advance(
        &self,
        device_id: Uuid,
        ts: DateTime<Utc>,
        ttl_secs: u64,
    ) -> Result<bool, AppError> {
        let moved: i64 = eval(
            &self.pool,
            ADVANCE_LUA,
            Self::key(device_id),
            &[format_cursor(ts), ttl_secs.to_string()],
        )
        .await?;
        Ok(moved == 1)
    }

    pub async fn get(&self, device_id: Uuid) -> Result<Option<DateTime<Utc>>, AppError> {
        let mut conn = conn(&self.pool).await?;
        let raw: Option<String> = conn.get(Self::key(device_id)).await.map_err(redis_err)?;
        match raw {
            None => Ok(None),
            Some(s) => DateTime::parse_from_rfc3339(&s)
                .map(|d| Some(d.with_timezone(&Utc)))
                .map_err(cache_err),
        }
    }
}

#[cfg(test)]
mod sentinel_url_tests {
    use super::*;

    #[test]
    fn plain_urls_are_not_sentinel_urls() {
        assert!(parse_sentinel_url("redis://localhost:6379").is_none());
        assert!(parse_sentinel_url("rediss://:pw@cache:6380/2").is_none());
        assert_eq!(describe("redis://localhost"), "one server");
    }

    #[test]
    fn sentinel_urls_are_read() {
        let t = parse_sentinel_url("redis+sentinel://s1:26380,s2,10.0.0.3:5000/pulsegrid")
            .unwrap()
            .unwrap();
        assert_eq!(
            t.sentinels,
            [
                ("s1".to_string(), 26380),
                ("s2".to_string(), 26379),
                ("10.0.0.3".to_string(), 5000)
            ]
        );
        assert_eq!(t.master, "pulsegrid");
        assert_eq!((t.db, t.username, t.password), (0, None, None));

        let t = parse_sentinel_url("redis+sentinel://app:p%40ss%3Aword@s1:26379/mymaster/3")
            .unwrap()
            .unwrap();
        assert_eq!(t.username.as_deref(), Some("app"));
        assert_eq!(t.password.as_deref(), Some("p@ss:word"));
        assert_eq!(t.db, 3);

        let t = parse_sentinel_url("redis+sentinel://:secret@s1/m")
            .unwrap()
            .unwrap();
        assert_eq!((t.username, t.password.as_deref()), (None, Some("secret")));
        assert_eq!(
            describe("redis+sentinel://:secret@s1,s2/m"),
            "master \"m\" through 2 Sentinel(s)"
        );
    }

    #[test]
    fn bad_sentinel_urls_are_refused() {
        for url in [
            "redis+sentinel://s1:26379",
            "redis+sentinel://s1:26379/",
            "redis+sentinel://s1,,s2/m",
            "redis+sentinel://s1:port/m",
            "redis+sentinel://s1:0/m",
            "redis+sentinel://:26379/m",
            "redis+sentinel://s1/m/x",
            "redis+sentinel://s1/m/1/2",
            "redis+sentinel://u:%zz@s1/m",
        ] {
            assert!(parse_sentinel_url(url).unwrap().is_err(), "{url}");
        }
        // The error never repeats the URL, which may hold a password.
        let e = parse_sentinel_url("redis+sentinel://:hunter2@s1")
            .unwrap()
            .unwrap_err();
        assert!(!e.to_string().contains("hunter2"));
    }
}
