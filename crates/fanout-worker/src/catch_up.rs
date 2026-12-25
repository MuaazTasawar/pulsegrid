//! What a worker missed while it had no connection to NATS.
//!
//! Devices that reconnect are sent what they missed (see [`crate::replay`]).
//! Devices whose sockets stayed open while the *worker* lost NATS notice
//! nothing and ask for nothing, yet an alert published in that time reached
//! no subscription here. So when the connection is back, the worker reads
//! the stored alerts of each of its shards and fans out those it never saw.
//!
//! The subscription is live again before the read (the client restores it
//! first on the same connection), so nothing falls between the two. An alert
//! can arrive both ways; like everywhere, devices de-duplicate by `id`.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use domain::{AlertEvent, ServerMessage};
use uuid::Uuid;

use crate::WorkerState;

/// How many messages of a shard are remembered as seen.
const REMEMBERED: usize = 4096;
/// The most missed messages of one shard that are sent afterwards; of more,
/// the newest.
const MAX_MISSED: usize = 5_000;
/// In a cluster, the other servers hear of the restored subscription a
/// moment later. A second read finds what was published in that moment.
const SECOND_READ_AFTER: Duration = Duration::from_secs(2);
const FIRST_RETRY_PAUSE: Duration = Duration::from_millis(250);
const MAX_RETRY_PAUSE: Duration = Duration::from_secs(5);

/// Several coordinators publish to a shard, so messages can arrive slightly
/// out of the order of their own times.
fn overlap() -> ChronoDuration {
    ChronoDuration::seconds(10)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Alert(Uuid, u32),
    Cancelled(Uuid),
}

impl Key {
    fn of(event: &AlertEvent) -> Self {
        match event {
            AlertEvent::Alert(alert) => Key::Alert(alert.id.0, alert.revision),
            AlertEvent::Cancelled { alert_id, .. } => Key::Cancelled(*alert_id),
        }
    }
}

/// The messages of one shard this worker already handled.
pub struct Seen {
    newest: DateTime<Utc>,
    keys: HashSet<Key>,
    order: VecDeque<Key>,
}

impl Seen {
    /// Nothing seen yet; what happened before `since` is not ours to send.
    pub fn new(since: DateTime<Utc>) -> Self {
        Self {
            newest: since,
            keys: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// Remembers a message. False if it was seen before.
    pub fn insert(&mut self, event: &AlertEvent) -> bool {
        self.newest = self.newest.max(event.at());
        let key = Key::of(event);
        if !self.keys.insert(key) {
            return false;
        }
        self.order.push_back(key);
        if self.order.len() > REMEMBERED {
            if let Some(oldest) = self.order.pop_front() {
                self.keys.remove(&oldest);
            }
        }
        true
    }

    /// From when the stream has to be read to find everything missed.
    pub fn resume_from(&self) -> DateTime<Utc> {
        self.newest - overlap()
    }
}

/// A stored event as the message it was published as.
pub fn to_payload(event: &AlertEvent) -> Option<Bytes> {
    match event {
        AlertEvent::Alert(alert) => serde_json::to_vec(alert).ok().map(Bytes::from),
        AlertEvent::Cancelled {
            alert_id,
            cancelled_at,
            reason,
            org,
        } => Some(Bytes::from(
            ServerMessage::AlertCancelled {
                alert_id: *alert_id,
                cancelled_at: *cancelled_at,
                reason: reason.clone(),
                org: org.clone(),
            }
            .to_json(),
        )),
    }
}

/// How often the connection to NATS was made so far. A change means it was
/// lost in between.
pub fn connection_count(state: &WorkerState) -> u64 {
    infra::nats::connection_count(&state.nats)
}

/// When the two reads after a reconnect start.
pub const READS_AFTER: [Duration; 2] = [Duration::ZERO, SECOND_READ_AFTER];

/// Reads what was stored for a shard after `since`, trying again until it
/// works: NATS may still be electing a leader or getting its stream back.
pub async fn read_missed(
    state: WorkerState,
    prefix: String,
    since: DateTime<Utc>,
    after: Duration,
) -> Vec<AlertEvent> {
    tokio::time::sleep(after).await;
    let mut pause = FIRST_RETRY_PAUSE;
    loop {
        match infra::nats::replay_alerts(&state.nats, &prefix, since, MAX_MISSED).await {
            Ok(events) => return events,
            Err(e) => {
                tracing::warn!(shard = %prefix, error = %e, "could not read the alerts missed without NATS; retrying");
            }
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_RETRY_PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::device::Location;
    use domain::{Alert, AlertSeverity};

    fn alert() -> Alert {
        Alert::new(
            Location::new(24.8607, 67.0011).unwrap(),
            1_000.0,
            AlertSeverity::Warning,
            "t".into(),
            "m".into(),
        )
        .unwrap()
    }

    #[test]
    fn revisions_and_the_cancellation_of_an_alert_are_seen_separately() {
        let first = alert();
        let mut second = first.clone();
        second.revision += 1;
        second.updated_at = Some(first.created_at + ChronoDuration::seconds(5));
        let cancelled = AlertEvent::Cancelled {
            alert_id: first.id.0,
            cancelled_at: first.created_at + ChronoDuration::seconds(60),
            reason: None,
            org: None,
        };
        let mut seen = Seen::new(first.created_at);
        for event in [
            AlertEvent::Alert(first.clone()),
            AlertEvent::Alert(second),
            cancelled.clone(),
        ] {
            assert!(seen.insert(&event));
            assert!(!seen.insert(&event));
        }
        // The read starts a little before the newest of them, and an older
        // message that comes late does not move that back.
        assert_eq!(seen.resume_from(), cancelled.at() - overlap());
        seen.insert(&AlertEvent::Alert(Alert {
            created_at: first.created_at - ChronoDuration::seconds(90),
            ..alert()
        }));
        assert_eq!(seen.resume_from(), cancelled.at() - overlap());
    }

    #[test]
    fn only_the_latest_messages_are_remembered() {
        let mut seen = Seen::new(Utc::now());
        let first = AlertEvent::Alert(alert());
        seen.insert(&first);
        for _ in 0..REMEMBERED {
            seen.insert(&AlertEvent::Alert(alert()));
        }
        assert_eq!(seen.keys.len(), REMEMBERED);
        assert_eq!(seen.order.len(), REMEMBERED);
        assert!(seen.insert(&first), "the oldest was forgotten");
    }

    #[test]
    fn a_stored_event_becomes_the_message_it_was() {
        let event = AlertEvent::Alert(alert());
        let cancelled = AlertEvent::Cancelled {
            alert_id: Uuid::new_v4(),
            cancelled_at: Utc::now(),
            reason: Some("false alarm".into()),
            org: None,
        };
        for event in [event, cancelled] {
            let payload = to_payload(&event).unwrap();
            assert_eq!(AlertEvent::parse(&payload).unwrap(), event);
        }
    }
}
