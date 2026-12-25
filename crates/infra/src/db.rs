use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use domain::device::Location;
use domain::{
    geo, polygon, Alert, AlertId, AlertSeverity, AppError, Device, DeviceId, Polygon, Polygons,
    Scope, Translations,
};
use serde::Serialize;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

/// When the database fails over, connections to the old primary either die
/// or, if it comes back as a replica, start refusing writes. Either sign
/// moves this mark to "now": every pooled connection made before it is then
/// discarded when it is next taken out, so the pool reconnects through the
/// failover endpoint (a Patroni or HAProxy address, a CloudNativePG `-rw`
/// service, a managed database's writer endpoint) to the new primary.
///
/// Milliseconds since [`epoch`]. One mark per process: a sign of failover
/// seen by one pool makes others reconnect too, which costs a reconnect
/// and nothing else.
static STALE_BEFORE_MS: AtomicU64 = AtomicU64::new(0);

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

fn now_ms() -> u64 {
    epoch().elapsed().as_millis() as u64
}

/// Why a new connection was refused in `after_connect`.
const READ_ONLY_SERVER: &str = "connected to a read-only server (a replica, not the primary)";

/// Marks every connection made until now as stale.
fn note_failover_sign(why: &str) {
    let now = now_ms();
    let before = STALE_BEFORE_MS.fetch_max(now, Ordering::Relaxed);
    // One warning per burst, not one per failed query.
    if now.saturating_sub(before) > 5_000 {
        tracing::warn!(
            reason = why,
            "the database looks like it failed over; reconnecting"
        );
    }
}

/// Whether a connection of this age was made before the last sign of
/// failover.
fn made_before_failover(age: Duration) -> bool {
    let stale_before = STALE_BEFORE_MS.load(Ordering::Relaxed);
    let created = now_ms().saturating_sub(age.as_millis() as u64);
    stale_before > 0 && created <= stale_before
}

/// SQLSTATEs that mean "this server cannot take the request now, another
/// might": a read-only transaction (a demoted primary), the server shutting
/// down or starting up, and the connection exceptions.
fn is_failover_state(code: &str) -> bool {
    matches!(code, "25006" | "57P01" | "57P02" | "57P03") || code.starts_with("08")
}

/// Maps a sqlx error to an application error. A pool timeout means every
/// connection was busy for the whole acquire timeout: the database is
/// overloaded for now, which is temporary and worth retrying, so it is
/// reported as "service unavailable" and not as an internal error. So are
/// lost connections and a server that refuses writes, which is what a
/// failover looks like from here; those also make the pool reconnect.
pub(crate) fn db_err(e: sqlx::Error) -> AppError {
    match e {
        sqlx::Error::PoolTimedOut => {
            AppError::ServiceUnavailable("the database is busy, try again shortly".into())
        }
        sqlx::Error::Database(ref db) if db.code().is_some_and(|c| is_failover_state(&c)) => {
            note_failover_sign(&format!("SQLSTATE {}", db.code().unwrap_or_default()));
            AppError::ServiceUnavailable("the database is not available, try again shortly".into())
        }
        sqlx::Error::Protocol(ref m) if m == READ_ONLY_SERVER => {
            AppError::ServiceUnavailable("the database is not available, try again shortly".into())
        }
        sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::WorkerCrashed => {
            note_failover_sign("connection lost");
            AppError::ServiceUnavailable("the database is not available, try again shortly".into())
        }
        other => AppError::Database(other.to_string()),
    }
}

pub async fn connect(database_url: &str) -> Result<PgPool, AppError> {
    PgPoolOptions::new()
        .max_connections(20)
        .acquire_timeout(Duration::from_secs(5))
        // A new connection that lands on a replica (the failover endpoint
        // not yet moved, or a read-only server named by mistake) is refused,
        // so the pool never hands one out.
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                let read_only: String = sqlx::query_scalar("SHOW transaction_read_only")
                    .fetch_one(&mut *conn)
                    .await?;
                if read_only == "on" {
                    note_failover_sign("connected to a read-only server");
                    return Err(sqlx::Error::Protocol(READ_ONLY_SERVER.into()));
                }
                Ok(())
            })
        })
        .before_acquire(|_conn, meta| {
            let fresh = !made_before_failover(meta.age);
            Box::pin(async move { Ok(fresh) })
        })
        .connect(database_url)
        .await
        .map_err(db_err)
}

/// Applies the migrations this build knows that the database does not have
/// yet. Migrations the database has but this build does not know are
/// ignored: they come from a newer build, and an older one must still start
/// after a rollback. That is safe because every migration only adds (tables,
/// columns that may be empty, indexes), so an older build never meets
/// anything it cannot handle.
pub async fn run_migrations(pool: &PgPool) -> Result<(), AppError> {
    let mut migrator = sqlx::migrate!("../../migrations");
    migrator.set_ignore_missing(true);
    migrator
        .run(pool)
        .await
        .map_err(|e| AppError::Database(e.to_string()))
}

/// Cheap liveness probe used by the readiness endpoints (2 s budget).
pub async fn ping(pool: &PgPool) -> Result<(), AppError> {
    ping_with_timeout(pool, Duration::from_secs(2)).await
}

/// Like `ping`, with a caller-chosen budget (tests on a loaded machine
/// use a generous one).
pub async fn ping_with_timeout(pool: &PgPool, timeout: Duration) -> Result<(), AppError> {
    match tokio::time::timeout(timeout, sqlx::query("SELECT 1").execute(pool)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(db_err(e)),
        Err(_) => Err(AppError::Database("postgres ping timed out".into())),
    }
}

/// SQL predicate "device lies inside the circle". It first applies the
/// cheap latitude/longitude bounding boxes (one or two, the second covers
/// an antimeridian wrap) and only then the exact haversine distance.
///
/// Placeholders: $2 center lat, $3 center lon, $4 min lat, $5 max lat,
/// $6/$7 first lon range, $8/$9 second lon range, $10 radius in meters.
macro_rules! in_circle_sql {
    () => {
        "(lat BETWEEN $4 AND $5 \
          AND ((lon BETWEEN $6 AND $7) OR (lon BETWEEN $8 AND $9)) \
          AND 2 * 6371000.0 * asin(LEAST(1.0, sqrt( \
                power(sin(radians(lat - $2) / 2), 2) \
              + cos(radians($2)) * cos(radians(lat)) * power(sin(radians(lon - $3) / 2), 2) \
          ))) <= $10)"
    };
}

/// SQL predicate "device lies inside one of the polygons": their bounds
/// first, then the ray-casting test of `Polygon::contains`, on the same
/// numbers. Edges are straight on a Web Mercator map, so the device's
/// latitude is turned into Mercator y; clamping it changes nothing, as a
/// polygon stays within 85 degrees, and keeps the logarithm finite. The
/// CASE keeps Postgres from dividing by an edge that does not cross.
///
/// Placeholders: $2 min lat, $3 max lat, $4 min lon, $5 max lon, then the
/// edges as arrays: $6 start y, $7 start lon, $8 end y, $9 end lon, and $10
/// the ring each belongs to. The device is inside a ring when a ray from it
/// crosses the ring's edges an odd number of times.
macro_rules! in_polygon_sql {
    () => {
        "(lat BETWEEN $2 AND $3 AND lon BETWEEN $4 AND $5 \
          AND EXISTS (SELECT 1 \
               FROM unnest($6::float8[], $7::float8[], $8::float8[], $9::float8[], $10::int4[]) \
                    AS e(y1, x1, y2, x2, ring), \
               LATERAL (SELECT ln(tan(pi() / 4 \
                        + radians(LEAST(GREATEST(lat, -89.0), 89.0)) / 2)) AS py) m \
               WHERE CASE WHEN (e.y1 > m.py) <> (e.y2 > m.py) \
                     THEN lon < (e.x2 - e.x1) * (m.py - e.y1) / (e.y2 - e.y1) + e.x1 \
                     ELSE false END \
               GROUP BY e.ring HAVING count(*) % 2 = 1))"
    };
}

/// The bound parameters for `in_circle_sql!`.
struct CircleParams {
    lat: f64,
    lon: f64,
    min_lat: f64,
    max_lat: f64,
    lon1: (f64, f64),
    lon2: (f64, f64),
    radius: f64,
}

impl CircleParams {
    fn new(center: &Location, radius_meters: f64) -> Result<Self, AppError> {
        let boxes = geo::bounding_boxes(center, radius_meters)?;
        let first = boxes[0];
        // BETWEEN with reversed bounds is always false, so (1, 0) is an
        // empty range for "no second box".
        let lon2 = boxes
            .get(1)
            .map(|b| (b.min_lon, b.max_lon))
            .unwrap_or((1.0, 0.0));
        Ok(Self {
            lat: center.lat,
            lon: center.lon,
            min_lat: first.min_lat,
            max_lat: first.max_lat,
            lon1: (first.min_lon, first.max_lon),
            lon2,
            radius: radius_meters,
        })
    }
}

/// Registered devices in a shard: the whole cell, and the part of it that
/// is inside the alert circle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardCounts {
    pub in_shard: i64,
    pub in_radius: i64,
}

/// A device reduced to what the dashboard map needs.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct DeviceSummary {
    pub id: Uuid,
    pub lat: f64,
    pub lon: f64,
    pub shard_prefix: String,
}

#[derive(Clone)]
pub struct DeviceRepository {
    pool: PgPool,
}

impl DeviceRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn insert(&self, device: &Device) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO devices (id, lat, lon, geohash, shard_prefix, registered_at, last_seen, org)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            "#,
        )
        .bind(device.id.0)
        .bind(device.location.lat)
        .bind(device.location.lon)
        .bind(&device.geohash)
        .bind(&device.shard_prefix)
        .bind(device.registered_at)
        .bind(device.last_seen)
        .bind(&device.org)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn update_location(
        &self,
        id: DeviceId,
        location: Location,
        geohash: &str,
        shard_prefix: &str,
    ) -> Result<(), AppError> {
        let result = sqlx::query(
            r#"
            UPDATE devices
            SET lat = $2, lon = $3, geohash = $4, shard_prefix = $5, last_seen = now()
            WHERE id = $1
            "#,
        )
        .bind(id.0)
        .bind(location.lat)
        .bind(location.lon)
        .bind(geohash)
        .bind(shard_prefix)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;

        if result.rows_affected() == 0 {
            return Err(AppError::DeviceNotFound(id.to_string()));
        }
        Ok(())
    }

    pub async fn find_by_id(&self, id: DeviceId) -> Result<Device, AppError> {
        let row = sqlx::query_as::<_, DeviceRow>(
            r#"SELECT id, lat, lon, geohash, shard_prefix, registered_at, last_seen, org
               FROM devices WHERE id = $1"#,
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::DeviceNotFound(id.to_string()))?;

        row.try_into()
    }

    /// Like `find_by_id`, for requests made with the device's own token: a
    /// revoked device is refused with `Unauthorized`. This is the durable
    /// half of revocation; the Redis list checked by the auth extractor is
    /// the fast half and can be lost (see migration 0003).
    pub async fn find_active_by_id(&self, id: DeviceId) -> Result<Device, AppError> {
        let row = sqlx::query_as::<_, ActiveDeviceRow>(
            r#"SELECT id, lat, lon, geohash, shard_prefix, registered_at, last_seen, org,
                      revoked_at IS NOT NULL AS revoked
               FROM devices WHERE id = $1"#,
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::DeviceNotFound(id.to_string()))?;

        if row.revoked {
            return Err(AppError::Unauthorized);
        }
        row.device.try_into()
    }

    /// Records that an operator revoked the device. Revoking twice keeps the
    /// first time. Errors with `DeviceNotFound` if there is no such device.
    pub async fn mark_revoked(&self, id: DeviceId) -> Result<(), AppError> {
        let result = sqlx::query(
            "UPDATE devices SET revoked_at = COALESCE(revoked_at, NOW()) WHERE id = $1",
        )
        .bind(id.0)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::DeviceNotFound(id.to_string()));
        }
        Ok(())
    }

    /// Counts every device assigned to a shard prefix (the whole cell).
    pub async fn count_in_shard(&self, shard_prefix: &str) -> Result<i64, AppError> {
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM devices WHERE shard_prefix = $1")
            .bind(shard_prefix)
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(count.0)
    }

    /// Counts the devices of one shard, and how many of them lie inside the
    /// alert circle, in a single pass over the shard's index range. For an
    /// alert of an organisation, only the devices of that `org` count.
    pub async fn count_in_shard_and_radius(
        &self,
        shard_prefix: &str,
        center: &Location,
        radius_meters: f64,
        org: Option<&str>,
    ) -> Result<ShardCounts, AppError> {
        let p = CircleParams::new(center, radius_meters)?;
        let (in_shard, in_radius): (i64, i64) = sqlx::query_as(concat!(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE ",
            in_circle_sql!(),
            ") FROM devices WHERE shard_prefix = $1 AND ($11::TEXT IS NULL OR org = $11)"
        ))
        .bind(shard_prefix)
        .bind(p.lat)
        .bind(p.lon)
        .bind(p.min_lat)
        .bind(p.max_lat)
        .bind(p.lon1.0)
        .bind(p.lon1.1)
        .bind(p.lon2.0)
        .bind(p.lon2.1)
        .bind(p.radius)
        .bind(org)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(ShardCounts {
            in_shard,
            in_radius,
        })
    }

    /// Counts the devices of one shard, and how many of them lie inside
    /// any of the polygons. The polygon counterpart of `count_in_shard_and_radius`.
    pub async fn count_in_shard_and_polygons(
        &self,
        shard_prefix: &str,
        polygons: &[Polygon],
        org: Option<&str>,
    ) -> Result<ShardCounts, AppError> {
        let b = polygon::bounds(polygons);
        let ([y1, x1, y2, x2], rings) = polygon::edges(polygons);
        let (in_shard, in_radius): (i64, i64) = sqlx::query_as(concat!(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE ",
            in_polygon_sql!(),
            ") FROM devices WHERE shard_prefix = $1 AND ($11::TEXT IS NULL OR org = $11)"
        ))
        .bind(shard_prefix)
        .bind(b.min_lat)
        .bind(b.max_lat)
        .bind(b.min_lon)
        .bind(b.max_lon)
        .bind(y1)
        .bind(x1)
        .bind(y2)
        .bind(x2)
        .bind(rings)
        .bind(org)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(ShardCounts {
            in_shard,
            in_radius,
        })
    }

    /// Devices inside any of the polygons, restricted to the given shard prefixes.
    /// The polygon counterpart of `list_in_circle`.
    pub async fn list_in_polygons(
        &self,
        shard_prefixes: &[String],
        polygons: &[Polygon],
        limit: i64,
        scope: &Scope,
    ) -> Result<Vec<DeviceSummary>, AppError> {
        let b = polygon::bounds(polygons);
        let ([y1, x1, y2, x2], rings) = polygon::edges(polygons);
        sqlx::query_as::<_, DeviceSummary>(concat!(
            "SELECT id, lat, lon, shard_prefix FROM devices \
             WHERE shard_prefix = ANY($1) AND ",
            in_polygon_sql!(),
            " AND ($12::TEXT IS NULL OR org = $12) ORDER BY id LIMIT $11"
        ))
        .bind(shard_prefixes)
        .bind(b.min_lat)
        .bind(b.max_lat)
        .bind(b.min_lon)
        .bind(b.max_lon)
        .bind(y1)
        .bind(x1)
        .bind(y2)
        .bind(x2)
        .bind(rings)
        .bind(limit)
        .bind(scope.org_name())
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    /// Devices inside the circle, restricted to the given shard prefixes
    /// (so the shard index does the heavy lifting). Used by the dashboard.
    pub async fn list_in_circle(
        &self,
        shard_prefixes: &[String],
        center: &Location,
        radius_meters: f64,
        limit: i64,
        scope: &Scope,
    ) -> Result<Vec<DeviceSummary>, AppError> {
        let p = CircleParams::new(center, radius_meters)?;
        // $1 is the shard list here, so the shared placeholders $2..$10
        // line up with the same binds as the count query.
        sqlx::query_as::<_, DeviceSummary>(concat!(
            "SELECT id, lat, lon, shard_prefix FROM devices \
             WHERE shard_prefix = ANY($1) AND ",
            in_circle_sql!(),
            " AND ($12::TEXT IS NULL OR org = $12) ORDER BY id LIMIT $11"
        ))
        .bind(shard_prefixes)
        .bind(p.lat)
        .bind(p.lon)
        .bind(p.min_lat)
        .bind(p.max_lat)
        .bind(p.lon1.0)
        .bind(p.lon1.1)
        .bind(p.lon2.0)
        .bind(p.lon2.1)
        .bind(p.radius)
        .bind(limit)
        .bind(scope.org_name())
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    /// `DeviceNotFound` unless the device exists and is in `scope`: an
    /// operator learns nothing about the devices of other organisations.
    pub async fn check_scope(&self, id: DeviceId, scope: &Scope) -> Result<(), AppError> {
        if scope.covers(self.find_by_id(id).await?.org.as_deref()) {
            Ok(())
        } else {
            Err(AppError::DeviceNotFound(id.to_string()))
        }
    }

    /// Marks a device as seen now (the client heartbeat).
    pub async fn touch(&self, id: DeviceId) -> Result<(), AppError> {
        let result = sqlx::query("UPDATE devices SET last_seen = now() WHERE id = $1")
            .bind(id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        if result.rows_affected() == 0 {
            return Err(AppError::DeviceNotFound(id.to_string()));
        }
        Ok(())
    }

    /// Deletes a device. Returns whether a row existed.
    pub async fn delete(&self, id: DeviceId) -> Result<bool, AppError> {
        let result = sqlx::query("DELETE FROM devices WHERE id = $1")
            .bind(id.0)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes up to `batch` devices not seen since `cutoff` (oldest
    /// first) and returns how many were removed. Call repeatedly until it
    /// returns less than `batch`.
    pub async fn purge_inactive(&self, cutoff: DateTime<Utc>, batch: i64) -> Result<u64, AppError> {
        let result = sqlx::query(
            r#"
            DELETE FROM devices WHERE id IN (
                SELECT id FROM devices WHERE last_seen < $1 ORDER BY last_seen LIMIT $2
            )
            "#,
        )
        .bind(cutoff)
        .bind(batch)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    pub async fn count_all(&self) -> Result<i64, AppError> {
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM devices")
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(count.0)
    }
}

#[derive(sqlx::FromRow)]
struct DeviceRow {
    id: Uuid,
    lat: f64,
    lon: f64,
    geohash: String,
    shard_prefix: String,
    registered_at: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    org: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ActiveDeviceRow {
    #[sqlx(flatten)]
    device: DeviceRow,
    revoked: bool,
}

impl TryFrom<DeviceRow> for Device {
    type Error = AppError;

    fn try_from(row: DeviceRow) -> Result<Self, Self::Error> {
        let location = Location::new(row.lat, row.lon)?;
        Ok(Device {
            id: DeviceId(row.id),
            location,
            geohash: row.geohash,
            shard_prefix: row.shard_prefix,
            registered_at: row.registered_at,
            last_seen: row.last_seen,
            org: row.org,
        })
    }
}

/// One audit-trail row: an alert published to one shard.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeliveryRecord {
    pub shard_prefix: String,
    pub published_at: DateTime<Utc>,
    /// Registered devices in the whole shard cell.
    pub devices_in_shard: i64,
    /// Registered devices inside the alert circle.
    pub devices_in_radius: i64,
}

/// Where an alert is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertStatus {
    /// Waiting for its `send_at`; no device has it yet.
    Scheduled,
    Active,
    Expired,
    Cancelled,
}

/// An alert as stored: its newest revision, and whether it still applies.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AlertRecord {
    #[serde(flatten)]
    pub alert: Alert,
    /// As of the moment the record was read.
    pub status: AlertStatus,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub cancel_reason: Option<String>,
    /// When a scheduled alert is due. Absent for one sent at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_at: Option<DateTime<Utc>>,
    /// When a scheduled alert was taken to be sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<DateTime<Utc>>,
}

impl AlertRecord {
    /// A scheduled alert that no device can have had yet: it was cancelled
    /// or changed before it was due.
    pub fn never_sent(&self) -> bool {
        self.send_at.is_some() && self.sent_at.is_none()
    }
}

/// What an update changes; None leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct AlertChanges {
    pub severity: Option<AlertSeverity>,
    pub title: Option<String>,
    pub message: Option<String>,
    /// Counted from now for an alert that was sent, and from its send time
    /// for one that is still scheduled. Checked by the caller.
    pub expires_in_seconds: Option<i64>,
    /// A new send time; only for an alert that is still scheduled.
    pub send_at: Option<DateTime<Utc>>,
    /// Replaces all translations; empty removes them. Checked by the caller.
    pub translations: Option<Translations>,
}

impl AlertChanges {
    /// New text without new translations: refused for an alert that has
    /// some, or devices in other languages would keep the old wording.
    fn outdates_translations(&self) -> bool {
        (self.title.is_some() || self.message.is_some()) && self.translations.is_none()
    }

    fn translations_column(&self) -> Option<sqlx::types::Json<&Translations>> {
        translations_column(self.translations.as_ref()?)
    }
}

/// NULL rather than an empty object.
fn translations_column(translations: &Translations) -> Option<sqlx::types::Json<&Translations>> {
    (!translations.is_empty()).then_some(sqlx::types::Json(translations))
}

/// A scheduled alert a coordinator has taken to send, with the shards it
/// still has to reach.
#[derive(Debug, Clone)]
pub struct DueAlert {
    pub record: AlertRecord,
    pub shards: Vec<String>,
}

const ALERT_COLUMNS: &str =
    "id, center_lat, center_lon, radius_meters, polygon, polygons, severity, title, message, \
     created_at, expires_at, revision, updated_at, cancelled_at, cancel_reason, send_at, sent_at, \
     language, translations, org";

#[derive(Clone)]
pub struct AlertRepository {
    pool: PgPool,
}

impl AlertRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn insert_alert(&self, alert: &Alert) -> Result<(), AppError> {
        self.insert(alert, None).await
    }

    /// Stores an alert to be sent at its `created_at` to `shards`; the
    /// scheduler (`claim_due`) sends it.
    pub async fn insert_scheduled(&self, alert: &Alert, shards: &[String]) -> Result<(), AppError> {
        self.insert(alert, Some(shards)).await
    }

    async fn insert(&self, alert: &Alert, scheduled: Option<&[String]>) -> Result<(), AppError> {
        let send_at = scheduled.map(|_| alert.created_at);
        sqlx::query(
            r#"
            INSERT INTO alerts (id, center_lat, center_lon, radius_meters, severity, title, message,
                                created_at, expires_at, polygon, send_at, retry_at, pending_shards,
                                language, translations, polygons, org)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, $12, $13, $14, $15, $16)
            "#,
        )
        .bind(alert.id.0)
        .bind(alert.center.lat)
        .bind(alert.center.lon)
        .bind(alert.radius_meters)
        .bind(alert.severity.as_str())
        .bind(&alert.title)
        .bind(&alert.message)
        .bind(alert.created_at)
        .bind(alert.expires_at)
        .bind(alert.polygon.as_ref().map(sqlx::types::Json))
        .bind(send_at)
        .bind(scheduled)
        .bind(&alert.language)
        .bind(translations_column(&alert.translations))
        .bind(alert.polygons.as_ref().map(sqlx::types::Json))
        .bind(&alert.org)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Changes an alert. One that is still scheduled is changed in place: no
    /// device has it, so it stays at revision 1. One that was sent gets its
    /// next revision, if it still applies at `now`. `Conflict` if it was
    /// cancelled or has expired, or for a new send time once it was sent.
    pub async fn update_alert(
        &self,
        id: AlertId,
        changes: &AlertChanges,
        now: DateTime<Utc>,
    ) -> Result<AlertRecord, AppError> {
        if let Some(record) = self.update_scheduled(id, changes, now).await? {
            return Ok(record);
        }
        if changes.send_at.is_some() {
            let record = self.get_alert(id).await?;
            check_translations_kept_up(&record, changes)?;
            return Err(AppError::Conflict(format!(
                "alert {} {} and its send time can no longer be changed",
                id.0,
                match record.status {
                    AlertStatus::Cancelled => "was cancelled",
                    AlertStatus::Expired => "has expired",
                    _ => "was already sent",
                }
            )));
        }
        let expires_at = changes
            .expires_in_seconds
            .map(|seconds| domain::alert::expiry_after(now, seconds))
            .transpose()?;
        // The time always moves forward, also when two coordinators' clocks
        // disagree: devices compare it with their replay cursor.
        let updated = sqlx::query_as::<_, AlertRow>(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE alerts SET
                severity = COALESCE($2, severity),
                title = COALESCE($3, title),
                message = COALESCE($4, message),
                expires_at = COALESCE($5, expires_at),
                translations = CASE WHEN $7 THEN $8 ELSE translations END,
                revision = revision + 1,
                updated_at = GREATEST($6, COALESCE(updated_at, created_at) + INTERVAL '1 microsecond')
            WHERE id = $1 AND cancelled_at IS NULL AND (expires_at IS NULL OR expires_at > $6)
              AND (send_at IS NULL OR sent_at IS NOT NULL)
              AND NOT ($9 AND translations IS NOT NULL)
            RETURNING {ALERT_COLUMNS}
            "#
        )))
        .bind(id.0)
        .bind(changes.severity.map(|s| s.as_str()))
        .bind(&changes.title)
        .bind(&changes.message)
        .bind(expires_at)
        .bind(now)
        .bind(changes.translations.is_some())
        .bind(changes.translations_column())
        .bind(changes.outdates_translations())
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        match updated {
            Some(row) => row.record(now),
            None => {
                let record = self.get_alert(id).await?;
                check_translations_kept_up(&record, changes)?;
                let why = match record.status {
                    AlertStatus::Cancelled => "was cancelled",
                    _ => "has expired",
                };
                Err(AppError::Conflict(format!(
                    "alert {} {why} and can no longer be changed",
                    id.0
                )))
            }
        }
    }

    /// Changes an alert that is still waiting to be sent; None if it is not
    /// (it was sent, cancelled or never scheduled). A new send time moves the
    /// expiry with it, so the alert applies for as long as before. The row
    /// lock orders this against `claim_due`: the scheduler sends either the
    /// old content or the new, never half of each.
    async fn update_scheduled(
        &self,
        id: AlertId,
        changes: &AlertChanges,
        now: DateTime<Utc>,
    ) -> Result<Option<AlertRecord>, AppError> {
        let row = sqlx::query_as::<_, AlertRow>(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE alerts SET
                severity = COALESCE($2, severity),
                title = COALESCE($3, title),
                message = COALESCE($4, message),
                expires_at = CASE
                    WHEN $5::bigint IS NOT NULL
                        THEN COALESCE($6, created_at) + $5::bigint * INTERVAL '1 second'
                    ELSE expires_at + (COALESCE($6, created_at) - created_at)
                END,
                created_at = COALESCE($6, created_at),
                send_at = COALESCE($6, send_at),
                retry_at = COALESCE($6, retry_at),
                translations = CASE WHEN $7 THEN $8 ELSE translations END
            WHERE id = $1 AND send_at IS NOT NULL AND sent_at IS NULL AND cancelled_at IS NULL
              AND NOT ($9 AND translations IS NOT NULL)
            RETURNING {ALERT_COLUMNS}
            "#
        )))
        .bind(id.0)
        .bind(changes.severity.map(|s| s.as_str()))
        .bind(&changes.title)
        .bind(&changes.message)
        .bind(changes.expires_in_seconds)
        .bind(changes.send_at)
        .bind(changes.translations.is_some())
        .bind(changes.translations_column())
        .bind(changes.outdates_translations())
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(|row| row.record(now)).transpose()
    }

    /// Takes up to `limit` scheduled alerts that are due at `now` and have
    /// shards left to reach, and hides them from other coordinators for
    /// `lease`. SKIP LOCKED lets several coordinators share the work without
    /// waiting for each other or sending one alert twice. The first claim
    /// marks the alert sent: from then on it is changed and cancelled like
    /// any other. A coordinator that stops before `finish_send` leaves the
    /// alert to be taken again once the lease ends.
    pub async fn claim_due(
        &self,
        now: DateTime<Utc>,
        lease: chrono::Duration,
        limit: i64,
    ) -> Result<Vec<DueAlert>, AppError> {
        let rows = sqlx::query_as::<_, DueRow>(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE alerts SET
                sent_at = COALESCE(sent_at, $1),
                retry_at = $2
            WHERE id IN (
                SELECT id FROM alerts
                WHERE pending_shards IS NOT NULL AND retry_at <= $1
                  AND cancelled_at IS NULL AND (expires_at IS NULL OR expires_at > $1)
                ORDER BY retry_at
                LIMIT $3
                FOR UPDATE SKIP LOCKED
            )
            RETURNING {ALERT_COLUMNS}, pending_shards
            "#
        )))
        .bind(now)
        .bind(now + lease)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(|row| {
                Ok(DueAlert {
                    record: row.alert.record(now)?,
                    shards: row.pending_shards.unwrap_or_default(),
                })
            })
            .collect()
    }

    /// Records the outcome of sending a claimed alert: the shards that still
    /// failed are tried again at `retry_at`; with none left the alert is
    /// done. A cancellation in the meantime has cleared the shards and stays.
    pub async fn finish_send(
        &self,
        id: AlertId,
        failed_shards: &[String],
        retry_at: DateTime<Utc>,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            UPDATE alerts SET
                pending_shards = CASE WHEN cardinality($2::text[]) = 0 THEN NULL ELSE $2::text[] END,
                retry_at = $3
            WHERE id = $1 AND pending_shards IS NOT NULL
            "#,
        )
        .bind(id.0)
        .bind(failed_shards)
        .bind(retry_at)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Cancels an alert. Cancelling it again changes nothing and returns the
    /// first cancellation, so a caller can repeat a request that did not
    /// reach every shard.
    pub async fn cancel_alert(
        &self,
        id: AlertId,
        reason: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<AlertRecord, AppError> {
        sqlx::query_as::<_, AlertRow>(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE alerts SET
                cancel_reason = CASE WHEN cancelled_at IS NULL THEN $2 ELSE cancel_reason END,
                cancelled_at = COALESCE(
                    cancelled_at,
                    GREATEST($3, COALESCE(updated_at, created_at) + INTERVAL '1 microsecond')
                ),
                pending_shards = NULL
            WHERE id = $1
            RETURNING {ALERT_COLUMNS}
            "#
        )))
        .bind(id.0)
        .bind(reason)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::NotFound(format!("alert {}", id.0)))?
        .record(now)
    }

    /// Records that an alert was published to a shard, with both the whole
    /// shard's device count and the in-circle count. Idempotent: a second
    /// call for the same (alert, shard) keeps the first row.
    pub async fn record_shard_delivery(
        &self,
        alert_id: AlertId,
        shard_prefix: &str,
        counts: ShardCounts,
    ) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO alert_deliveries
                (id, alert_id, shard_prefix, published_at, devices_in_shard, devices_in_radius)
            VALUES ($1, $2, $3, $6, $4, $5)
            ON CONFLICT (alert_id, shard_prefix) DO NOTHING
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(alert_id.0)
        .bind(shard_prefix)
        .bind(counts.in_shard as i32)
        .bind(counts.in_radius as i32)
        .bind(Utc::now())
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Legacy form that only knows the whole-shard count (the in-circle
    /// count is stored as 0). Prefer `record_shard_delivery`.
    pub async fn record_delivery(
        &self,
        alert_id: AlertId,
        shard_prefix: &str,
        devices_in_shard: i64,
    ) -> Result<(), AppError> {
        self.record_shard_delivery(
            alert_id,
            shard_prefix,
            ShardCounts {
                in_shard: devices_in_shard,
                in_radius: 0,
            },
        )
        .await
    }

    pub async fn get_alert(&self, id: AlertId) -> Result<AlertRecord, AppError> {
        sqlx::query_as::<_, AlertRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {ALERT_COLUMNS} FROM alerts WHERE id = $1"
        )))
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::NotFound(format!("alert {}", id.0)))?
        .record(Utc::now())
    }

    /// The alerts in `scope`, newest first.
    pub async fn recent_alerts(
        &self,
        limit: i64,
        scope: &Scope,
    ) -> Result<Vec<AlertRecord>, AppError> {
        let rows = sqlx::query_as::<_, AlertRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {ALERT_COLUMNS} FROM alerts WHERE $2::TEXT IS NULL OR org = $2 \
             ORDER BY created_at DESC LIMIT $1"
        )))
        .bind(limit)
        .bind(scope.org_name())
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let now = Utc::now();
        rows.into_iter().map(|row| row.record(now)).collect()
    }

    pub async fn list_deliveries(
        &self,
        alert_id: AlertId,
    ) -> Result<Vec<DeliveryRecord>, AppError> {
        let rows = sqlx::query_as::<_, DeliveryRow>(
            r#"SELECT shard_prefix, published_at, devices_in_shard, devices_in_radius
               FROM alert_deliveries WHERE alert_id = $1 ORDER BY shard_prefix"#,
        )
        .bind(alert_id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| DeliveryRecord {
                shard_prefix: r.shard_prefix,
                published_at: r.published_at,
                devices_in_shard: r.devices_in_shard as i64,
                devices_in_radius: r.devices_in_radius as i64,
            })
            .collect())
    }

    /// Deletes up to `batch` alerts older than `cutoff` (their delivery
    /// rows go with them via ON DELETE CASCADE) and returns how many.
    pub async fn purge_older_than(
        &self,
        cutoff: DateTime<Utc>,
        batch: i64,
    ) -> Result<u64, AppError> {
        let result = sqlx::query(
            r#"
            DELETE FROM alerts WHERE id IN (
                SELECT id FROM alerts WHERE created_at < $1 ORDER BY created_at LIMIT $2
            )
            "#,
        )
        .bind(cutoff)
        .bind(batch)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }
}

/// Explains a change that was refused because it left translations behind.
/// Nothing to say about an alert that can no longer be changed at all.
fn check_translations_kept_up(
    record: &AlertRecord,
    changes: &AlertChanges,
) -> Result<(), AppError> {
    let open = matches!(record.status, AlertStatus::Active | AlertStatus::Scheduled);
    if open && changes.outdates_translations() && !record.alert.translations.is_empty() {
        return Err(AppError::Validation(
            "this alert has translations: give new ones with the new text, or {} to remove them"
                .into(),
        ));
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct AlertRow {
    id: Uuid,
    center_lat: f64,
    center_lon: f64,
    radius_meters: f64,
    polygon: Option<sqlx::types::Json<Polygon>>,
    polygons: Option<sqlx::types::Json<Polygons>>,
    severity: String,
    title: String,
    message: String,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    revision: i32,
    updated_at: Option<DateTime<Utc>>,
    cancelled_at: Option<DateTime<Utc>>,
    cancel_reason: Option<String>,
    send_at: Option<DateTime<Utc>>,
    sent_at: Option<DateTime<Utc>>,
    language: Option<String>,
    translations: Option<sqlx::types::Json<Translations>>,
    org: Option<String>,
}

#[derive(sqlx::FromRow)]
struct DueRow {
    #[sqlx(flatten)]
    alert: AlertRow,
    pending_shards: Option<Vec<String>>,
}

impl AlertRow {
    fn record(self, now: DateTime<Utc>) -> Result<AlertRecord, AppError> {
        let severity = AlertSeverity::parse(&self.severity)
            .ok_or_else(|| AppError::Database(format!("unknown severity '{}'", self.severity)))?;
        let alert = Alert {
            id: AlertId(self.id),
            center: Location::new(self.center_lat, self.center_lon)?,
            radius_meters: self.radius_meters,
            polygon: self.polygon.map(|p| p.0),
            polygons: self.polygons.map(|p| p.0),
            severity,
            title: self.title,
            message: self.message,
            language: self.language,
            translations: self.translations.map(|t| t.0).unwrap_or_default(),
            created_at: self.created_at,
            expires_at: self.expires_at,
            revision: self.revision.max(1) as u32,
            updated_at: self.updated_at,
            org: self.org,
        };
        let status = if self.cancelled_at.is_some() {
            AlertStatus::Cancelled
        } else if self.send_at.is_some() && self.sent_at.is_none() {
            AlertStatus::Scheduled
        } else if alert.is_expired(now) {
            AlertStatus::Expired
        } else {
            AlertStatus::Active
        };
        Ok(AlertRecord {
            alert,
            status,
            cancelled_at: self.cancelled_at,
            cancel_reason: self.cancel_reason,
            send_at: self.send_at,
            sent_at: self.sent_at,
        })
    }
}

/// One privileged action, as written to the audit trail.
#[derive(Debug, Clone)]
pub struct NewOperatorAction<'a> {
    pub operator: &'a str,
    /// The role of the key that was used.
    pub role: Option<&'a str>,
    pub action: &'a str,
    pub target: &'a str,
    pub outcome: &'a str,
    pub request_id: Option<&'a str>,
    /// The operator's organisation, whose admins may read the entry.
    pub org: Option<&'a str>,
}

/// One row of the audit trail, as read back.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct OperatorAction {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub operator: String,
    /// The role of the key that was used; empty for entries written before
    /// roles existed.
    pub role: Option<String>,
    pub action: String,
    pub target: String,
    pub outcome: String,
    pub request_id: Option<String>,
    /// The operator's organisation; absent for one of the whole deployment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
}

/// What to list from the audit trail. Every filter is optional; `before_id`
/// pages backwards (pass the smallest id of the previous page).
#[derive(Debug, Clone, Default)]
pub struct AuditFilter {
    pub operator: Option<String>,
    pub action: Option<String>,
    pub target: Option<String>,
    pub before_id: Option<i64>,
    /// Only what operators of this organisation did.
    pub org: Option<String>,
    pub limit: i64,
}

/// The record of who did what (`operator_actions`).
#[derive(Clone)]
pub struct AuditRepository {
    pool: PgPool,
}

impl AuditRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn record(&self, entry: &NewOperatorAction<'_>) -> Result<(), AppError> {
        sqlx::query(
            r#"
            INSERT INTO operator_actions (operator, role, action, target, outcome, request_id, org)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            "#,
        )
        .bind(entry.operator)
        .bind(entry.role)
        .bind(entry.action)
        .bind(entry.target)
        .bind(entry.outcome)
        .bind(entry.request_id)
        .bind(entry.org)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Newest first.
    pub async fn list(&self, filter: &AuditFilter) -> Result<Vec<OperatorAction>, AppError> {
        sqlx::query_as::<_, OperatorAction>(
            r#"
            SELECT id, at, operator, role, action, target, outcome, request_id, org
            FROM operator_actions
            WHERE ($1::TEXT IS NULL OR operator = $1)
              AND ($2::TEXT IS NULL OR action = $2)
              AND ($3::TEXT IS NULL OR target = $3)
              AND ($4::BIGINT IS NULL OR id < $4)
              AND ($6::TEXT IS NULL OR org = $6)
            ORDER BY id DESC
            LIMIT $5
            "#,
        )
        .bind(filter.operator.as_deref())
        .bind(filter.action.as_deref())
        .bind(filter.target.as_deref())
        .bind(filter.before_id)
        .bind(filter.limit)
        .bind(filter.org.as_deref())
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    /// Deletes up to `batch` entries older than `cutoff` and returns how many.
    pub async fn purge_older_than(
        &self,
        cutoff: DateTime<Utc>,
        batch: i64,
    ) -> Result<u64, AppError> {
        let result = sqlx::query(
            r#"
            DELETE FROM operator_actions WHERE id IN (
                SELECT id FROM operator_actions WHERE at < $1 ORDER BY id LIMIT $2
            )
            "#,
        )
        .bind(cutoff)
        .bind(batch)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(result.rows_affected())
    }
}

#[derive(sqlx::FromRow)]
struct DeliveryRow {
    shard_prefix: String,
    published_at: DateTime<Utc>,
    devices_in_shard: i32,
    devices_in_radius: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failover_states_are_recognised() {
        for code in ["25006", "57P01", "57P02", "57P03", "08006", "08001"] {
            assert!(is_failover_state(code), "{code}");
        }
        for code in ["23505", "42P01", "40001", "22P02"] {
            assert!(!is_failover_state(code), "{code}");
        }
    }

    #[test]
    fn lost_connections_and_replicas_are_service_unavailable() {
        let io = sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        assert!(matches!(db_err(io), AppError::ServiceUnavailable(_)));
        let replica = sqlx::Error::Protocol(READ_ONLY_SERVER.into());
        assert!(matches!(db_err(replica), AppError::ServiceUnavailable(_)));
        let other = sqlx::Error::Protocol("something else".into());
        assert!(matches!(db_err(other), AppError::Database(_)));
    }

    #[test]
    fn connections_made_before_a_failover_sign_are_stale() {
        // Make the process epoch old enough to have history.
        let _ = epoch();
        std::thread::sleep(Duration::from_millis(30));
        note_failover_sign("test");
        // A connection made 10 s ago predates the sign...
        assert!(made_before_failover(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(20));
        // ...one made just now does not.
        assert!(!made_before_failover(Duration::from_millis(1)));
    }

    #[test]
    fn a_busy_pool_is_service_unavailable_not_an_internal_error() {
        assert!(matches!(
            db_err(sqlx::Error::PoolTimedOut),
            AppError::ServiceUnavailable(_)
        ));
    }

    #[test]
    fn other_database_errors_stay_database_errors() {
        assert!(matches!(
            db_err(sqlx::Error::RowNotFound),
            AppError::Database(_)
        ));
    }
}
