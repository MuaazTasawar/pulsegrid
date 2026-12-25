//! Wire-level contracts shared by the coordinator and the fanout worker:
//! NATS subject names, WebSocket control frames and telemetry payloads.
//! Keeping them in one place means publisher and subscriber can never
//! drift on a subject name or a JSON shape.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::alert::Alert;
use crate::org;

/// Name of the JetStream stream that durably stores published alerts.
pub const ALERT_STREAM_NAME: &str = "ALERTS";
/// Prefix of the per-shard alert subjects: `alerts.geo.<shard_prefix>`.
pub const ALERT_SUBJECT_PREFIX: &str = "alerts.geo.";
/// Wildcard covering every alert subject (what the stream captures).
pub const ALERT_SUBJECT_WILDCARD: &str = "alerts.geo.>";
/// Prefix of per-device control subjects: `control.device.<device_id>`.
pub const CONTROL_SUBJECT_PREFIX: &str = "control.device.";
/// Wildcard every worker subscribes to for control messages.
pub const CONTROL_SUBJECT_WILDCARD: &str = "control.device.*";
/// Subject workers publish per-shard delivery telemetry on.
pub const TELEMETRY_DELIVERY_SUBJECT: &str = "telemetry.delivery";

pub fn alert_subject(shard_prefix: &str) -> String {
    format!("{ALERT_SUBJECT_PREFIX}{shard_prefix}")
}

pub fn control_subject(device_id: Uuid) -> String {
    format!("{CONTROL_SUBJECT_PREFIX}{device_id}")
}

/// Extracts the device id from a `control.device.<uuid>` subject.
pub fn device_id_from_control_subject(subject: &str) -> Option<Uuid> {
    subject
        .strip_prefix(CONTROL_SUBJECT_PREFIX)
        .and_then(|rest| Uuid::parse_str(rest).ok())
}

/// Control frames pushed to a device. They travel over NATS
/// (`control.device.<id>`) from the coordinator to the worker and are then
/// forwarded unchanged to the device as a WebSocket **text** frame.
/// (Alerts themselves are **binary** frames.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// The device moved into another shard. It must reconnect to `ws_url`
    /// (None if no worker has claimed the new shard yet).
    ShardChanged {
        shard_prefix: String,
        ws_url: Option<String>,
    },
    /// The device's access was revoked or the device was deregistered.
    Revoked,
    /// The device moved but is still in the same shard. The worker applies
    /// this to its own record of where the device is (so alerts are filtered
    /// by its real position) and does NOT forward it to the device.
    LocationUpdated { lat: f64, lon: f64 },
    /// Sent once after a reconnect replay finished.
    ReplayComplete { replayed: usize },
    /// The device's shard moved to another worker (a pool rebalanced). The
    /// connection is closed after this; ask the coordinator for a new
    /// ticket, which names the new worker, and reconnect. Missed alerts are
    /// replayed as after any reconnect.
    ShardMoved { shard_prefix: String },
    /// An operator called an alert off. Sent to every device connected in
    /// the alert's shards, also those outside its circle: one of them may
    /// have received the alert and moved since. A device that does not know
    /// the alert ignores it.
    AlertCancelled {
        alert_id: Uuid,
        cancelled_at: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The organisation of the alert: only its devices are told.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        org: Option<String>,
    },
    /// The answer to a device's `ping`.
    Pong,
}

/// What the alert subjects (`alerts.geo.<shard>`) and the stream behind them
/// carry: an alert, or the news that one was cancelled. Cancellations go the
/// same way as alerts so that they are stored, and a device that was away
/// hears of them too.
// Nearly every event is an alert, and they are handled one at a time: a box
// would cost an allocation each and save nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum AlertEvent {
    /// A new alert, or a new revision of one.
    Alert(Alert),
    Cancelled {
        alert_id: Uuid,
        cancelled_at: DateTime<Utc>,
        reason: Option<String>,
        org: Option<String>,
    },
}

impl AlertEvent {
    pub fn parse(payload: &[u8]) -> Result<Self, serde_json::Error> {
        let not_an_alert = match serde_json::from_slice::<Alert>(payload) {
            Ok(alert) => return Ok(Self::Alert(alert)),
            Err(e) => e,
        };
        match serde_json::from_slice(payload) {
            Ok(ServerMessage::AlertCancelled {
                alert_id,
                cancelled_at,
                reason,
                org,
            }) => Ok(Self::Cancelled {
                alert_id,
                cancelled_at,
                reason,
                org,
            }),
            _ => Err(not_an_alert),
        }
    }

    /// The organisation it belongs to; None: it is for every device.
    pub fn org(&self) -> Option<&str> {
        match self {
            Self::Alert(alert) => alert.org.as_deref(),
            Self::Cancelled { org, .. } => org.as_deref(),
        }
    }

    /// Whether a device of this organisation is to hear of it.
    pub fn is_for(&self, device_org: Option<&str>) -> bool {
        org::reaches(self.org(), device_org)
    }

    /// When it happened, compared with a device's replay cursor.
    pub fn at(&self) -> DateTime<Utc> {
        match self {
            Self::Alert(alert) => alert.revised_at(),
            Self::Cancelled { cancelled_at, .. } => *cancelled_at,
        }
    }
}

impl ServerMessage {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("ServerMessage is always serializable")
    }
}

/// Frames a device may send to the worker (WebSocket text frames).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// Acknowledges an alert. Echo the alert's `id` and, as `created_at`,
    /// its `updated_at` if it has one and its `created_at` if not (for a
    /// cancellation, its `cancelled_at`); the worker stores that time as the
    /// device's replay cursor.
    Ack {
        alert_id: Uuid,
        created_at: DateTime<Utc>,
    },
    /// Asks for a `pong`, so that a device can tell a dead connection from
    /// a quiet one. The worker's own protocol-level pings do not help it:
    /// browsers and most mobile runtimes answer those without telling the app.
    Ping,
}

/// What a delivery report is about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryKind {
    #[default]
    Alert,
    Update,
    Cancellation,
}

/// What a worker reports after fanning one alert out to one shard.
/// Feeds the live dashboard and the per-alert stats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeliveryTelemetry {
    pub alert_id: Uuid,
    /// Absent in the reports of older workers, which only know alerts.
    #[serde(default)]
    pub kind: DeliveryKind,
    pub shard_prefix: String,
    /// The alert's organisation, whose operators may see this report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// Sockets the alert was queued to.
    pub delivered: usize,
    /// Sockets skipped because their outbound queue was full.
    pub dropped: usize,
    /// Sockets in the shard that were outside the alert circle. Those of
    /// other organisations are not counted anywhere.
    pub filtered_out: usize,
    pub broadcast_duration_us: u64,
    pub worker_id: String,
    pub at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_are_consistent() {
        assert_eq!(alert_subject("tkrt"), "alerts.geo.tkrt");
        let id = Uuid::new_v4();
        let subject = control_subject(id);
        assert_eq!(device_id_from_control_subject(&subject), Some(id));
        assert_eq!(device_id_from_control_subject("alerts.geo.tkrt"), None);
        assert_eq!(
            device_id_from_control_subject("control.device.not-a-uuid"),
            None
        );
    }

    #[test]
    fn server_message_json_shape() {
        let m = ServerMessage::ShardChanged {
            shard_prefix: "tkrw".into(),
            ws_url: Some("ws://h:1".into()),
        };
        let v: serde_json::Value = serde_json::from_str(&m.to_json()).unwrap();
        assert_eq!(v["type"], "shard_changed");
        assert_eq!(v["shard_prefix"], "tkrw");
        assert_eq!(ServerMessage::Revoked.to_json(), r#"{"type":"revoked"}"#);
        let back: ServerMessage = serde_json::from_str(&m.to_json()).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn location_updated_json_shape() {
        let m = ServerMessage::LocationUpdated {
            lat: 24.9,
            lon: 67.1,
        };
        let v: serde_json::Value = serde_json::from_str(&m.to_json()).unwrap();
        assert_eq!(v["type"], "location_updated");
        assert_eq!(v["lat"], 24.9);
        let back: ServerMessage = serde_json::from_str(&m.to_json()).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn alert_events_tell_alerts_from_cancellations() {
        let alert = Alert::new(
            crate::device::Location::new(24.8607, 67.0011).unwrap(),
            100.0,
            crate::alert::AlertSeverity::Info,
            "t".into(),
            "m".into(),
        )
        .unwrap();
        let bytes = serde_json::to_vec(&alert).unwrap();
        let event = AlertEvent::parse(&bytes).unwrap();
        assert_eq!(event.at(), alert.created_at);
        assert_eq!(event, AlertEvent::Alert(alert.clone()));

        let at = alert.created_at + chrono::Duration::seconds(9);
        for (reason, org) in [
            (None, None),
            (Some("false alarm".to_string()), Some("acme".to_string())),
        ] {
            let message = ServerMessage::AlertCancelled {
                alert_id: alert.id.0,
                cancelled_at: at,
                reason: reason.clone(),
                org: org.clone(),
            };
            let event = AlertEvent::parse(message.to_json().as_bytes()).unwrap();
            assert_eq!(event.at(), at);
            assert!(event.is_for(Some("acme")));
            assert_eq!(event.is_for(Some("bolt")), org.is_none());
            assert_eq!(
                event,
                AlertEvent::Cancelled {
                    alert_id: alert.id.0,
                    cancelled_at: at,
                    reason,
                    org,
                }
            );
        }

        // Control messages for one device have no business here.
        for bad in [r#"{"type":"revoked"}"#, "{}", "not json", ""] {
            assert!(AlertEvent::parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_report_without_a_kind_is_about_an_alert() {
        let old = r#"{"alert_id":"29be0c7d-3a52-4b0e-9d1e-7f1f0c6b9a11","shard_prefix":"tkrt",
            "delivered":1,"dropped":0,"filtered_out":0,"broadcast_duration_us":5,
            "worker_id":"w","at":"2026-10-21T10:15:30Z"}"#;
        let report: DeliveryTelemetry = serde_json::from_str(old).unwrap();
        assert_eq!(report.kind, DeliveryKind::Alert);
    }

    #[test]
    fn client_ack_parses() {
        let raw = r#"{"type":"ack","alert_id":"29be0c7d-3a52-4b0e-9d1e-7f1f0c6b9a11","created_at":"2026-10-21T10:15:30Z"}"#;
        let m: ClientMessage = serde_json::from_str(raw).unwrap();
        assert!(matches!(m, ClientMessage::Ack { .. }));
        let ping: ClientMessage = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
        assert_eq!(ping, ClientMessage::Ping);
        assert_eq!(ServerMessage::Pong.to_json(), r#"{"type":"pong"}"#);
        assert!(serde_json::from_str::<ClientMessage>(r#"{"type":"nope"}"#).is_err());
    }
}
