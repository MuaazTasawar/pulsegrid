use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::device::Location;
use crate::errors::AppError;
use crate::geo;
use crate::protocol;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AlertId(pub Uuid);

impl AlertId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for AlertId {
    fn default() -> Self {
        Self::new()
    }
}

/// Serialized in lowercase everywhere (API request, NATS payload,
/// WebSocket push) so clients see one consistent spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertSeverity {
    Info,
    Warning,
    Critical,
}

impl AlertSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            AlertSeverity::Info => "info",
            AlertSeverity::Warning => "warning",
            AlertSeverity::Critical => "critical",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "info" => Some(AlertSeverity::Info),
            "warning" => Some(AlertSeverity::Warning),
            "critical" => Some(AlertSeverity::Critical),
            _ => None,
        }
    }
}

/// The longest an alert may be set to last.
pub const MAX_EXPIRY_SECS: i64 = 30 * 24 * 3600;

fn first_revision() -> u32 {
    1
}

fn is_first_revision(revision: &u32) -> bool {
    *revision == 1
}

/// A dispatchable alert: a center point, a radius, and a payload. This is
/// the domain-level shape -- api-coordinator turns this into one NATS
/// publish per shard prefix returned by `target_shard_prefixes`.
///
/// An update is the same alert (same `id`) published again with a higher
/// `revision`. The fields an ordinary alert does not use are left out of
/// the JSON, so it looks as it did before they existed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Alert {
    pub id: AlertId,
    pub center: Location,
    pub radius_meters: f64,
    pub severity: AlertSeverity,
    pub title: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
    /// When the alert stops applying. None: it does not expire by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// 1 for the alert as first sent, one more for each update.
    #[serde(default = "first_revision", skip_serializing_if = "is_first_revision")]
    pub revision: u32,
    /// When this revision was made; None for the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

/// The moment an alert sent or updated at `now` expires, or why the number
/// of seconds asked for is not acceptable.
pub fn expiry_after(now: DateTime<Utc>, seconds: i64) -> Result<DateTime<Utc>, AppError> {
    if !(1..=MAX_EXPIRY_SECS).contains(&seconds) {
        return Err(AppError::Validation(format!(
            "expires_in_seconds must be between 1 and {MAX_EXPIRY_SECS}"
        )));
    }
    Ok(now + Duration::seconds(seconds))
}

impl Alert {
    pub fn new(
        center: Location,
        radius_meters: f64,
        severity: AlertSeverity,
        title: String,
        message: String,
    ) -> Result<Self, AppError> {
        crate::geo::check_radius(radius_meters)?;
        if title.trim().is_empty() {
            return Err(AppError::Validation("alert title cannot be empty".into()));
        }
        Ok(Self {
            id: AlertId::new(),
            center,
            radius_meters,
            severity,
            title,
            message,
            // As precise as Postgres keeps it, so that an update, which is read
            // back from there, carries the same time as the alert did.
            created_at: Utc::now().trunc_subsecs(6),
            expires_at: None,
            revision: first_revision(),
            updated_at: None,
        })
    }

    /// The same alert, expiring `seconds` after it was created.
    pub fn expiring_in(mut self, seconds: i64) -> Result<Self, AppError> {
        self.expires_at = Some(expiry_after(self.created_at, seconds)?);
        Ok(self)
    }

    /// When this revision was made: what a device acknowledges, and what
    /// replay compares with its cursor.
    pub fn revised_at(&self) -> DateTime<Utc> {
        self.updated_at.unwrap_or(self.created_at)
    }

    pub fn is_update(&self) -> bool {
        self.revision > 1
    }

    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }

    /// Resolves this alert to the concrete set of shard prefixes it needs
    /// to be published to.
    pub fn target_shard_prefixes(&self) -> Result<Vec<String>, AppError> {
        geo::shard_prefixes_for_radius(&self.center, self.radius_meters)
    }

    /// Whether a point lies inside the alert circle (great-circle distance
    /// <= radius). The fanout worker uses this to deliver to the circle
    /// itself instead of the whole shard cell.
    pub fn contains(&self, point: &Location) -> bool {
        geo::distance_meters(&self.center, point) <= self.radius_meters
    }

    /// The NATS subject an alert is published to for a given shard prefix.
    pub fn nats_subject_for_prefix(prefix: &str) -> String {
        protocol::alert_subject(prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn karachi() -> Location {
        Location::new(24.8607, 67.0011).unwrap()
    }

    #[test]
    fn severity_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&AlertSeverity::Critical).unwrap(),
            "\"critical\""
        );
        let parsed: AlertSeverity = serde_json::from_str("\"warning\"").unwrap();
        assert_eq!(parsed, AlertSeverity::Warning);
        assert!(serde_json::from_str::<AlertSeverity>("\"Critical\"").is_err());
    }

    #[test]
    fn severity_string_helpers_roundtrip() {
        for s in [
            AlertSeverity::Info,
            AlertSeverity::Warning,
            AlertSeverity::Critical,
        ] {
            assert_eq!(AlertSeverity::parse(s.as_str()), Some(s));
        }
        assert_eq!(AlertSeverity::parse("nope"), None);
    }

    #[test]
    fn new_validates_radius_and_title() {
        let c = karachi();
        assert!(Alert::new(c, 0.0, AlertSeverity::Info, "t".into(), "m".into()).is_err());
        assert!(Alert::new(c, 500_001.0, AlertSeverity::Info, "t".into(), "m".into()).is_err());
        assert!(Alert::new(c, 100.0, AlertSeverity::Info, "  ".into(), "m".into()).is_err());
        assert!(Alert::new(c, 100.0, AlertSeverity::Info, "t".into(), "m".into()).is_ok());
    }

    #[test]
    fn contains_respects_radius() {
        let alert = Alert::new(
            karachi(),
            5_000.0,
            AlertSeverity::Warning,
            "t".into(),
            "m".into(),
        )
        .unwrap();
        assert!(alert.contains(&karachi()));
        // ~2.2 km north
        assert!(alert.contains(&Location::new(24.8807, 67.0011).unwrap()));
        // ~11 km north
        assert!(!alert.contains(&Location::new(24.9607, 67.0011).unwrap()));
    }

    #[test]
    fn payload_json_shape() {
        let alert = Alert::new(
            karachi(),
            5_000.0,
            AlertSeverity::Critical,
            "t".into(),
            "m".into(),
        )
        .unwrap();
        let v: serde_json::Value = serde_json::to_value(&alert).unwrap();
        assert_eq!(v["severity"], "critical");
        assert!(v["id"].is_string());
        assert_eq!(v["radius_meters"], 5000.0);
        assert_eq!(Alert::nats_subject_for_prefix("tkrt"), "alerts.geo.tkrt");
        // Nothing new in the JSON of an alert that uses nothing new.
        for field in ["expires_at", "revision", "updated_at"] {
            assert!(v.get(field).is_none(), "{field}");
        }
        assert_eq!(serde_json::from_value::<Alert>(v).unwrap(), alert);
    }

    #[test]
    fn expiry_is_bounded_and_relative_to_creation() {
        let make = || {
            Alert::new(
                karachi(),
                100.0,
                AlertSeverity::Info,
                "t".into(),
                "m".into(),
            )
            .unwrap()
        };
        assert!(!make().is_expired(Utc::now() + Duration::days(3650)));
        for bad in [0, -1, MAX_EXPIRY_SECS + 1, i64::MIN, i64::MAX] {
            assert!(make().expiring_in(bad).is_err(), "{bad}");
        }
        let alert = make().expiring_in(60).unwrap();
        assert!(!alert.is_expired(alert.created_at + Duration::seconds(59)));
        assert!(alert.is_expired(alert.created_at + Duration::seconds(60)));
        assert!(make().expiring_in(MAX_EXPIRY_SECS).is_ok());
    }

    #[test]
    fn an_update_is_dated_by_when_it_was_made() {
        let mut alert = Alert::new(
            karachi(),
            100.0,
            AlertSeverity::Info,
            "t".into(),
            "m".into(),
        )
        .unwrap();
        assert!(!alert.is_update());
        assert_eq!(alert.revised_at(), alert.created_at);
        let later = alert.created_at + Duration::seconds(5);
        alert.revision = 2;
        alert.updated_at = Some(later);
        assert!(alert.is_update());
        assert_eq!(alert.revised_at(), later);
        let v = serde_json::to_value(&alert).unwrap();
        assert_eq!(v["revision"], 2);
        assert_eq!(serde_json::from_value::<Alert>(v).unwrap(), alert);
    }
}
