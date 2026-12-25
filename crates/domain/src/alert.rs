use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::device::Location;
use crate::errors::AppError;
use crate::geo;
use crate::language::{self, Translations};
use crate::org;
use crate::polygon::{self, Polygon, Polygons};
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
/// The furthest ahead an alert may be scheduled.
pub const MAX_SCHEDULE_SECS: i64 = 30 * 24 * 3600;

/// Why `send_at` cannot be used as of `now`, if it cannot: it must lie in
/// the future and at most `MAX_SCHEDULE_SECS` ahead.
pub fn check_send_at(send_at: DateTime<Utc>, now: DateTime<Utc>) -> Result<(), AppError> {
    if send_at <= now {
        return Err(AppError::Validation(
            "send_at must be in the future; leave it out to send the alert now".into(),
        ));
    }
    if send_at > now + Duration::seconds(MAX_SCHEDULE_SECS) {
        return Err(AppError::Validation(format!(
            "send_at can be at most {} days ahead",
            MAX_SCHEDULE_SECS / 86_400
        )));
    }
    Ok(())
}

fn first_revision() -> u32 {
    1
}

fn is_first_revision(revision: &u32) -> bool {
    *revision == 1
}

/// A dispatchable alert: an area and a payload. The area is a circle, or
/// polygons together with a circle that contains them. This is the
/// domain-level shape -- api-coordinator turns this into one NATS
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
    /// When set, the alert covers this polygon, and `center` and
    /// `radius_meters` give a circle around it. A worker of a version
    /// before polygons delivers to that whole circle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polygon: Option<Polygon>,
    /// Instead of `polygon`: an area of several, or one that crosses the
    /// antimeridian. A separate field, because a worker of the version before
    /// could not read these in `polygon` and would lose the alert; this field
    /// it ignores, and delivers to the circle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polygons: Option<Polygons>,
    pub severity: AlertSeverity,
    pub title: String,
    pub message: String,
    /// What `title` and `message` are written in, if the operator said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// The same text in other languages. A device that named its language
    /// is sent only the text that suits it (see `in_translation`).
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub translations: Translations,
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
    /// The organisation whose devices get it; None: every device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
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
        Self::build(center, radius_meters, severity, title, message)
    }

    /// An alert covering a polygon.
    pub fn with_polygon(
        polygon: Polygon,
        severity: AlertSeverity,
        title: String,
        message: String,
    ) -> Result<Self, AppError> {
        Self::with_polygons(polygon.into(), severity, title, message)
    }

    /// An alert covering one or more polygons.
    pub fn with_polygons(
        area: Polygons,
        severity: AlertSeverity,
        title: String,
        message: String,
    ) -> Result<Self, AppError> {
        let (center, radius_meters) = polygon::enclosing_circle(&area);
        let mut alert = Self::build(center, radius_meters, severity, title, message)?;
        if area.len() == 1 && area[0].is_plain() {
            alert.polygon = area.into_parts().pop();
        } else {
            alert.polygons = Some(area);
        }
        Ok(alert)
    }

    fn build(
        center: Location,
        radius_meters: f64,
        severity: AlertSeverity,
        title: String,
        message: String,
    ) -> Result<Self, AppError> {
        if title.trim().is_empty() {
            return Err(AppError::Validation("alert title cannot be empty".into()));
        }
        Ok(Self {
            id: AlertId::new(),
            center,
            radius_meters,
            polygon: None,
            polygons: None,
            severity,
            title,
            message,
            language: None,
            translations: Translations::new(),
            // As precise as Postgres keeps it, so that an update, which is read
            // back from there, carries the same time as the alert did.
            created_at: Utc::now().trunc_subsecs(6),
            expires_at: None,
            revision: first_revision(),
            updated_at: None,
            org: None,
        })
    }

    /// The same alert with its text in more languages, all checked.
    pub fn with_translations(
        mut self,
        language: Option<&str>,
        translations: Translations,
    ) -> Result<Self, AppError> {
        self.language = language.map(language::check_tag).transpose()?;
        self.translations = language::check_translations(translations)?;
        if let Some(main) = &self.language {
            if self.translations.contains_key(main) {
                return Err(AppError::Validation(format!(
                    "title and message are in '{main}' already; it cannot also be a translation"
                )));
            }
        }
        Ok(self)
    }

    /// The translation for a device that asked for `wanted` (a normalized
    /// tag); None for the main text.
    pub fn translation_for(&self, wanted: &str) -> Option<&str> {
        language::choose(&self.translations, self.language.as_deref(), wanted)
    }

    /// This alert as one device gets it: only the text of `translation`
    /// (from `translation_for`), with `language` saying what it is in.
    pub fn in_translation(&self, translation: Option<&str>) -> Self {
        let mut alert = self.clone();
        let mut translations = std::mem::take(&mut alert.translations);
        if let Some((tag, text)) = translation.and_then(|t| translations.remove_entry(t)) {
            alert.title = text.title;
            alert.message = text.message;
            alert.language = Some(tag);
        }
        alert
    }

    /// The same alert, to be sent at `send_at`: that becomes its creation
    /// time, which is what devices see and what an expiry counts from.
    pub fn scheduled_for(mut self, send_at: DateTime<Utc>) -> Self {
        self.created_at = send_at.trunc_subsecs(6);
        self
    }

    /// The same alert, expiring `seconds` after it was created.
    pub fn expiring_in(mut self, seconds: i64) -> Result<Self, AppError> {
        self.expires_at = Some(expiry_after(self.created_at, seconds)?);
        Ok(self)
    }

    /// The same alert, only for the devices of `org` (every device if None).
    pub fn for_org(mut self, org: Option<String>) -> Self {
        self.org = org;
        self
    }

    /// Whether the alert is meant for a device of this organisation,
    /// wherever the device is.
    pub fn is_for(&self, device_org: Option<&str>) -> bool {
        org::reaches(self.org.as_deref(), device_org)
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
    /// to be published to: the cells its circle reaches, or for polygons,
    /// the cells they reach.
    pub fn target_shard_prefixes(&self) -> Result<Vec<String>, AppError> {
        match self.polygons() {
            [] => geo::shard_prefixes_for_radius(&self.center, self.radius_meters),
            parts => polygon::shard_prefixes(parts),
        }
    }

    /// The polygons the alert covers; none if it covers its circle.
    pub fn polygons(&self) -> &[Polygon] {
        match &self.polygons {
            Some(polygons) => polygons,
            None => self.polygon.as_slice(),
        }
    }

    /// Whether a point lies inside the alert's area: its polygons, or else
    /// its circle (great-circle distance <= radius). The fanout worker uses
    /// this to deliver to the area itself instead of the whole shard cell.
    pub fn contains(&self, point: &Location) -> bool {
        match self.polygons() {
            [] => geo::distance_meters(&self.center, point) <= self.radius_meters,
            parts => polygon::contains(parts, point),
        }
    }

    /// The NATS subject an alert is published to for a given shard prefix.
    pub fn nats_subject_for_prefix(prefix: &str) -> String {
        protocol::alert_subject(prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::Translation;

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
        for field in [
            "expires_at",
            "revision",
            "updated_at",
            "polygon",
            "polygons",
        ] {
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
    fn a_device_gets_one_text_and_an_untranslated_alert_looks_as_before() {
        let plain = Alert::new(
            karachi(),
            100.0,
            AlertSeverity::Info,
            "t".into(),
            "m".into(),
        );
        let plain = plain.unwrap();
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json.get("language").is_none() && json.get("translations").is_none());

        let urdu = Translation {
            title: "سیلاب".into(),
            message: "علاقہ خالی کریں".into(),
        };
        let given = Translations::from([("UR".to_string(), urdu.clone())]);
        assert!(plain
            .clone()
            .with_translations(Some("ur"), given.clone())
            .is_err());
        let alert = plain.with_translations(Some("en-GB"), given).unwrap();
        let back: Alert = serde_json::from_slice(&serde_json::to_vec(&alert).unwrap()).unwrap();
        assert_eq!(back, alert);

        let chosen = alert.translation_for("ur-pk");
        let local = alert.in_translation(chosen);
        assert_eq!((local.title, local.message), (urdu.title, urdu.message));
        assert_eq!(local.language.as_deref(), Some("ur"));
        assert!(local.translations.is_empty());

        let main = alert.in_translation(alert.translation_for("fr"));
        assert_eq!(main.title, "t");
        assert_eq!(main.language.as_deref(), Some("en-gb"));
        assert!(main.translations.is_empty());
        assert_eq!(main.id, alert.id);
    }

    #[test]
    fn a_scheduled_alert_expires_counting_from_its_send_time() {
        let now = Utc::now();
        let send_at = now + Duration::hours(2);
        assert!(check_send_at(send_at, now).is_ok());
        for bad in [
            now,
            now - Duration::seconds(1),
            now + Duration::seconds(MAX_SCHEDULE_SECS + 1),
        ] {
            assert!(check_send_at(bad, now).is_err(), "{bad}");
        }
        let alert = Alert::new(
            karachi(),
            100.0,
            AlertSeverity::Info,
            "t".into(),
            "m".into(),
        )
        .unwrap()
        .scheduled_for(send_at)
        .expiring_in(600)
        .unwrap();
        assert_eq!(alert.created_at, send_at.trunc_subsecs(6));
        assert_eq!(
            alert.expires_at,
            Some(alert.created_at + Duration::seconds(600))
        );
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

    /// A thin L-shaped polygon around Karachi: its circle covers far more.
    fn l_shape() -> Polygon {
        let loc = |lat, lon| Location::new(lat, lon).unwrap();
        Polygon::new(vec![
            loc(24.70, 66.90),
            loc(24.70, 67.30),
            loc(24.75, 67.30),
            loc(24.75, 66.95),
            loc(25.10, 66.95),
            loc(25.10, 66.90),
        ])
        .unwrap()
    }

    #[test]
    fn a_polygon_alert_covers_its_polygon_only() {
        let alert =
            Alert::with_polygon(l_shape(), AlertSeverity::Warning, "t".into(), "m".into()).unwrap();
        let loc = |lat, lon| Location::new(lat, lon).unwrap();
        assert!(alert.contains(&loc(24.72, 67.2)));
        assert!(alert.contains(&loc(25.0, 66.92)));
        // Inside the circle around it, outside the L.
        assert!(geo::distance_meters(&alert.center, &loc(25.0, 67.2)) < alert.radius_meters);
        assert!(!alert.contains(&loc(25.0, 67.2)));
    }

    #[test]
    fn a_polygon_alert_goes_to_the_cells_its_polygon_reaches() {
        let alert =
            Alert::with_polygon(l_shape(), AlertSeverity::Warning, "t".into(), "m".into()).unwrap();
        let prefixes = alert.target_shard_prefixes().unwrap();
        let circle = geo::shard_prefixes_for_radius(&alert.center, alert.radius_meters).unwrap();
        assert!(prefixes.len() < circle.len(), "{prefixes:?} vs {circle:?}");
        assert!(prefixes.iter().all(|p| circle.contains(p)));
        // Every corner's cell is among them.
        for v in l_shape().vertices() {
            let cell = geo::shard_prefix_of(&geo::encode_location(v).unwrap());
            assert!(prefixes.contains(&cell), "{cell}");
        }
    }

    #[test]
    fn what_earlier_workers_cannot_read_goes_in_a_field_of_its_own() {
        let sent = |text: &str| {
            let area = Polygons::parse(text).unwrap();
            let alert =
                Alert::with_polygons(area, AlertSeverity::Info, "t".into(), "m".into()).unwrap();
            let v = serde_json::to_value(&alert).unwrap();
            assert_eq!(serde_json::from_value::<Alert>(v.clone()).unwrap(), alert);
            (v.get("polygon").is_some(), v.get("polygons").is_some())
        };
        assert_eq!(sent("0,0;0,1;1,1"), (true, false));
        assert_eq!(sent("0,0;0,1;1,1|2,2;2,3;3,3"), (false, true));
        assert_eq!(sent("0,179;0,-179;1,-179"), (false, true));
        // Not across the line, but the version before took it to be.
        assert_eq!(sent("0,180;0,-179;1,-179"), (false, true));
    }

    #[test]
    fn a_polygon_alert_round_trips_through_json() {
        let alert =
            Alert::with_polygon(l_shape(), AlertSeverity::Info, "t".into(), "m".into()).unwrap();
        let v = serde_json::to_value(&alert).unwrap();
        assert_eq!(v["polygon"].as_array().unwrap().len(), 6);
        assert!(v["radius_meters"].as_f64().unwrap() > 0.0);
        assert_eq!(serde_json::from_value::<Alert>(v.clone()).unwrap(), alert);
        // A worker without polygons reads it as its circle.
        let mut old = v;
        old.as_object_mut().unwrap().remove("polygon");
        let circle: Alert = serde_json::from_value(old).unwrap();
        assert!(circle.contains(&Location::new(25.0, 67.2).unwrap()));
    }
}
