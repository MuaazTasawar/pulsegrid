//! Enrolment keys: what `POST /devices/register` needs when registration
//! is controlled (`DEVICE_ENROLMENT=key`).
//!
//! Only a hash of each key is stored; working out the hash, and making the
//! key in the first place, is the coordinator's job. The repository never
//! sees a key.

use chrono::{DateTime, Utc};
use domain::{AppError, Device, Scope};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::db_err;

/// Whether a key can still be used to register a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnrolmentKeyStatus {
    Active,
    Expired,
    /// `max_devices` registrations have been made with it.
    UsedUp,
    Revoked,
}

/// An enrolment key as an admin sees it. The key itself is not here: it is
/// shown once, when it is created.
#[derive(Debug, Clone, Serialize)]
pub struct EnrolmentKey {
    pub id: Uuid,
    pub name: String,
    /// The first characters of the key, to tell keys apart.
    pub key_prefix: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub max_devices: Option<i32>,
    pub devices_enrolled: i32,
    pub revoked_at: Option<DateTime<Utc>>,
    pub status: EnrolmentKeyStatus,
    /// The organisation that devices registering with it belong to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
}

/// What is stored for a new key.
#[derive(Debug, Clone)]
pub struct NewEnrolmentKey<'a> {
    pub id: Uuid,
    pub name: &'a str,
    /// SHA-256 of the key, lower-case hex.
    pub key_hash: &'a str,
    pub key_prefix: &'a str,
    pub created_by: &'a str,
    pub expires_at: Option<DateTime<Utc>>,
    pub max_devices: Option<i32>,
    pub org: Option<&'a str>,
}

#[derive(sqlx::FromRow)]
struct KeyRow {
    id: Uuid,
    name: String,
    key_prefix: String,
    created_by: String,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    max_devices: Option<i32>,
    devices_enrolled: i32,
    revoked_at: Option<DateTime<Utc>>,
    org: Option<String>,
}

impl KeyRow {
    fn into_key(self, now: DateTime<Utc>) -> EnrolmentKey {
        let status = if self.revoked_at.is_some() {
            EnrolmentKeyStatus::Revoked
        } else if self.expires_at.is_some_and(|at| at <= now) {
            EnrolmentKeyStatus::Expired
        } else if self
            .max_devices
            .is_some_and(|max| self.devices_enrolled >= max)
        {
            EnrolmentKeyStatus::UsedUp
        } else {
            EnrolmentKeyStatus::Active
        };
        EnrolmentKey {
            id: self.id,
            name: self.name,
            key_prefix: self.key_prefix,
            created_by: self.created_by,
            created_at: self.created_at,
            expires_at: self.expires_at,
            max_devices: self.max_devices,
            devices_enrolled: self.devices_enrolled,
            revoked_at: self.revoked_at,
            status,
            org: self.org,
        }
    }
}

const KEY_COLUMNS: &str = "id, name, key_prefix, created_by, created_at, expires_at, \
     max_devices, devices_enrolled, revoked_at, org";

/// What became of a revocation.
#[derive(Debug, Clone)]
pub struct KeyRevocation {
    pub key: EnrolmentKey,
    /// The devices that were revoked with the key, when that was asked for:
    /// those registered with it and not already revoked.
    pub devices_revoked: Vec<Uuid>,
}

/// What a registration with a key came to.
#[derive(Debug, Clone)]
pub struct Enrolled {
    pub key_id: Uuid,
    /// The key's organisation, which is now the device's.
    pub org: Option<String>,
}

#[derive(Clone)]
pub struct EnrolmentKeyRepository {
    pool: PgPool,
}

impl EnrolmentKeyRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn create(&self, key: &NewEnrolmentKey<'_>) -> Result<EnrolmentKey, AppError> {
        let row: KeyRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO enrolment_keys \
                 (id, name, key_hash, key_prefix, created_by, expires_at, max_devices, org) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             RETURNING {KEY_COLUMNS}"
        )))
        .bind(key.id)
        .bind(key.name)
        .bind(key.key_hash)
        .bind(key.key_prefix)
        .bind(key.created_by)
        .bind(key.expires_at)
        .bind(key.max_devices)
        .bind(key.org)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_key(Utc::now()))
    }

    /// Every key in `scope`, newest first, revoked and expired ones included.
    pub async fn list(&self, scope: &Scope) -> Result<Vec<EnrolmentKey>, AppError> {
        let rows: Vec<KeyRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {KEY_COLUMNS} FROM enrolment_keys \
             WHERE $1::TEXT IS NULL OR org = $1 ORDER BY created_at DESC, id"
        )))
        .bind(scope.org_name())
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let now = Utc::now();
        Ok(rows.into_iter().map(|r| r.into_key(now)).collect())
    }

    /// Revokes a key (again, harmlessly: the first time is kept) and, when
    /// `with_devices` is true, marks every device registered with it as
    /// revoked in the same transaction. Telling Redis and the devices is
    /// the caller's job. `None` when there is no such key in `scope`.
    pub async fn revoke(
        &self,
        id: Uuid,
        with_devices: bool,
        scope: &Scope,
    ) -> Result<Option<KeyRevocation>, AppError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row: Option<KeyRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "UPDATE enrolment_keys SET revoked_at = COALESCE(revoked_at, now()) \
             WHERE id = $1 AND ($2::TEXT IS NULL OR org = $2) RETURNING {KEY_COLUMNS}"
        )))
        .bind(id)
        .bind(scope.org_name())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let devices_revoked = if with_devices {
            sqlx::query_scalar(
                "UPDATE devices SET revoked_at = now() \
                 WHERE enrolment_key_id = $1 AND revoked_at IS NULL RETURNING id",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?
        } else {
            Vec::new()
        };
        tx.commit().await.map_err(db_err)?;
        Ok(Some(KeyRevocation {
            key: row.into_key(Utc::now()),
            devices_revoked,
        }))
    }

    /// Stores a device that registered with the key whose hash is
    /// `key_hash`, and counts the registration against the key, in one
    /// transaction. The device belongs to the key's organisation, whatever
    /// `device` says. `None` (and nothing stored) when no usable key has that
    /// hash: unknown, revoked, expired or used up.
    pub async fn enrol(
        &self,
        device: &Device,
        key_hash: &str,
    ) -> Result<Option<Enrolled>, AppError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        // The row lock this takes is what keeps `max_devices` exact when
        // many devices register with the same key at once.
        let enrolled: Option<(Uuid, Option<String>)> = sqlx::query_as(
            r#"
            UPDATE enrolment_keys SET devices_enrolled = devices_enrolled + 1
            WHERE key_hash = $1
              AND revoked_at IS NULL
              AND (expires_at IS NULL OR expires_at > now())
              AND (max_devices IS NULL OR devices_enrolled < max_devices)
            RETURNING id, org
            "#,
        )
        .bind(key_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some((key_id, org)) = enrolled else {
            return Ok(None);
        };
        sqlx::query(
            r#"
            INSERT INTO devices
                (id, lat, lon, geohash, shard_prefix, registered_at, last_seen, enrolment_key_id,
                 org)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            "#,
        )
        .bind(device.id.0)
        .bind(device.location.lat)
        .bind(device.location.lon)
        .bind(&device.geohash)
        .bind(&device.shard_prefix)
        .bind(device.registered_at)
        .bind(device.last_seen)
        .bind(key_id)
        .bind(&org)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(Enrolled { key_id, org }))
    }

    /// Gives back the place a registration took, when the registration
    /// could not be finished and its device was removed again.
    pub async fn release(&self, key_id: Uuid) -> Result<(), AppError> {
        sqlx::query(
            "UPDATE enrolment_keys SET devices_enrolled = GREATEST(devices_enrolled - 1, 0) \
             WHERE id = $1",
        )
        .bind(key_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn row() -> KeyRow {
        KeyRow {
            id: Uuid::nil(),
            name: "field team".into(),
            key_prefix: "pgek_abcdefg".into(),
            created_by: "alice".into(),
            created_at: Utc::now(),
            expires_at: None,
            max_devices: None,
            devices_enrolled: 0,
            revoked_at: None,
            org: None,
        }
    }

    #[test]
    fn status_says_why_a_key_cannot_be_used() {
        let now = Utc::now();
        assert_eq!(row().into_key(now).status, EnrolmentKeyStatus::Active);

        let expired = KeyRow {
            expires_at: Some(now - Duration::seconds(1)),
            ..row()
        };
        assert_eq!(expired.into_key(now).status, EnrolmentKeyStatus::Expired);

        let used_up = KeyRow {
            max_devices: Some(3),
            devices_enrolled: 3,
            ..row()
        };
        assert_eq!(used_up.into_key(now).status, EnrolmentKeyStatus::UsedUp);

        let room_left = KeyRow {
            max_devices: Some(3),
            devices_enrolled: 2,
            expires_at: Some(now + Duration::hours(1)),
            ..row()
        };
        assert_eq!(room_left.into_key(now).status, EnrolmentKeyStatus::Active);

        // Revoked wins over everything else.
        let revoked = KeyRow {
            revoked_at: Some(now),
            expires_at: Some(now - Duration::seconds(1)),
            max_devices: Some(1),
            devices_enrolled: 1,
            ..row()
        };
        assert_eq!(revoked.into_key(now).status, EnrolmentKeyStatus::Revoked);
    }
}
