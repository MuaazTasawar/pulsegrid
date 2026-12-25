//! Durable delivery for devices that were offline.
//!
//! Alerts are stored in JetStream. When a device connects, the worker looks
//! up the device's *cursor* (the newest alert it acknowledged), reads the
//! alerts stored since then for the device's shard, keeps the ones whose
//! circle contains the device, and sends them. The device moves its cursor
//! forward by sending `{"type":"ack","alert_id":...,"created_at":...}`.
//!
//! Delivery is therefore at-least-once: during a reconnect an alert can
//! arrive both live and by replay, so clients must de-duplicate by `id`.
//! The overlap is deliberate: with clocks that disagree, a duplicate is
//! acceptable and a lost alert is not.
//!
//! Only what still applies is sent: the newest revision of an alert that was
//! updated, nothing of one that expired, and for one that was cancelled the
//! cancellation itself, because the device may have received the alert
//! before it went away.
//!
//! A read that fails (Redis or NATS is failing over) is tried again for as
//! long as the device stays connected. Giving up would leave a connection
//! that looks healthy while the alerts the device missed are never sent.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use domain::device::Location;
use domain::{Alert, AlertEvent, AlertId, AppError, ServerMessage};
use infra::metrics::{Counter, Histogram, Registry, LAG_BUCKETS_SECONDS};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::connection_registry::Outbound;
use crate::ws::Authorized;
use crate::WorkerState;

/// How long a device's cursor is remembered.
pub const ACK_CURSOR_TTL_SECS: u64 = 7 * 24 * 3600;
/// At most one cursor write per connection per this interval.
pub const ACK_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// How many stored alerts one replay reads from the stream.
const MAX_STREAM_READ: usize = 500;
/// How long the replay task waits for room in a device's queue.
const SEND_WAIT: Duration = Duration::from_secs(10);
/// The longest one read of the cursor or the stream may take.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The pause after the first failed read; it doubles up to the maximum.
const FIRST_RETRY_PAUSE: Duration = Duration::from_millis(250);
const MAX_RETRY_PAUSE: Duration = Duration::from_secs(15);

/// A device with no cursor (new, or one that never acknowledges) is sent the
/// alerts of the last five minutes.
fn no_cursor_window() -> ChronoDuration {
    ChronoDuration::seconds(300)
}

/// Alerts created up to this long after the connection was made are still
/// replayed, in case the worker's and the coordinator's clocks disagree.
fn replay_overlap() -> ChronoDuration {
    ChronoDuration::seconds(5)
}

/// An acknowledgement claiming to be from further in the future than this is
/// ignored, so a device cannot push its own cursor past real alerts.
fn future_ack_tolerance() -> ChronoDuration {
    ChronoDuration::seconds(60)
}

/// Counters for replay and acknowledgements.
pub struct ReplayMetrics {
    pub replays: Arc<Counter>,
    pub replay_duration: Arc<Histogram>,
    pub replayed_alerts: Arc<Counter>,
    pub replay_failures: Arc<Counter>,
    pub acks: Arc<Counter>,
    pub acks_ignored: Arc<Counter>,
    pub bad_messages: Arc<Counter>,
}

impl ReplayMetrics {
    pub fn new(registry: &Registry) -> Arc<Self> {
        Arc::new(Self {
            replays: registry.counter(
                "pulsegrid_worker_replays_total",
                "Reconnect replays that ran to the end.",
            ),
            replay_duration: registry.histogram(
                "pulsegrid_worker_replay_duration_seconds",
                "Time for a reconnect replay that ran to the end: reading the cursor and the stream, and queueing the missed alerts.",
                LAG_BUCKETS_SECONDS,
            ),
            replayed_alerts: registry.counter(
                "pulsegrid_worker_replayed_alerts_total",
                "Missed alerts sent to reconnecting devices.",
            ),
            replay_failures: registry.counter(
                "pulsegrid_worker_replay_failures_total",
                "Failed attempts at a reconnect replay. Reads are tried again while the device stays connected.",
            ),
            acks: registry.counter(
                "pulsegrid_worker_acks_total",
                "Acknowledgements accepted from devices.",
            ),
            acks_ignored: registry.counter(
                "pulsegrid_worker_acks_ignored_total",
                "Acknowledgements ignored (timestamp too far in the future).",
            ),
            bad_messages: registry.counter(
                "pulsegrid_worker_bad_client_messages_total",
                "Text frames from devices that were not understood.",
            ),
        })
    }
}

/// What to do with one acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOutcome {
    /// Not acceptable (timestamp too far in the future).
    Ignored,
    /// Accepted and remembered; it will be written with a later one.
    Buffered,
    /// Accepted: write this value as the device's cursor now.
    Write(DateTime<Utc>),
}

/// Limits how often a connection writes its cursor to Redis. A chatty client
/// that acknowledges every alert costs one write per interval, not one per
/// alert; the newest value always wins and the cursor never moves backwards.
pub struct AckBatcher {
    min_interval: Duration,
    last_write: Option<Instant>,
    pending: Option<DateTime<Utc>>,
}

impl AckBatcher {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_write: None,
            pending: None,
        }
    }

    /// `ts` is the acknowledged alert's creation time, `wall_now` the current
    /// time and `now` a monotonic clock reading.
    pub fn offer(
        &mut self,
        ts: DateTime<Utc>,
        wall_now: DateTime<Utc>,
        now: Instant,
    ) -> AckOutcome {
        if ts > wall_now + future_ack_tolerance() {
            return AckOutcome::Ignored;
        }
        let best = match self.pending {
            Some(pending) if pending >= ts => pending,
            _ => ts,
        };
        self.pending = Some(best);

        let due = match self.last_write {
            Some(last) => now.duration_since(last) >= self.min_interval,
            None => true,
        };
        if due {
            self.last_write = Some(now);
            match self.pending.take() {
                Some(value) => AckOutcome::Write(value),
                None => AckOutcome::Buffered,
            }
        } else {
            AckOutcome::Buffered
        }
    }

    /// What is still waiting to be written (call when the connection ends).
    pub fn take_pending(&mut self) -> Option<DateTime<Utc>> {
        self.pending.take()
    }
}

/// Chooses what to send from the stored events (oldest first).
///
/// Of the alerts: the newest revision of each, if its circle contains the
/// device, it was not cancelled or expired by `now`, and it was not created
/// long after the connection was made (those arrive live). If more than
/// `limit` remain, the newest `limit` are kept. Cancellations are always
/// sent, and do not count towards the limit. A device that asked for a
/// `language` gets a translated alert in the text that suits it.
pub fn plan_replay(
    events: Vec<AlertEvent>,
    location: &Location,
    language: Option<&str>,
    connected_at: DateTime<Utc>,
    now: DateTime<Utc>,
    limit: usize,
) -> Vec<Outbound> {
    let upper = connected_at + replay_overlap();
    let mut cancelled: HashSet<Uuid> = HashSet::new();
    let mut newest: HashMap<AlertId, u32> = HashMap::new();
    for event in &events {
        match event {
            AlertEvent::Alert(alert) => {
                let revision = newest.entry(alert.id).or_default();
                *revision = alert.revision.max(*revision);
            }
            AlertEvent::Cancelled { alert_id, .. } => {
                cancelled.insert(*alert_id);
            }
        }
    }
    let mut applies = |alert: &Alert| {
        alert.created_at < upper
            && alert.contains(location)
            && !alert.is_expired(now)
            && !cancelled.contains(&alert.id.0)
            // Taken out, so that a revision stored twice is sent once.
            && newest.get(&alert.id) == Some(&alert.revision)
            && newest.remove(&alert.id).is_some()
    };

    let mut alerts = 0usize;
    let mut plan: Vec<Outbound> = Vec::new();
    for event in events {
        match event {
            AlertEvent::Alert(alert) => {
                if applies(&alert) {
                    let alert = match language {
                        Some(wanted) => alert.in_translation(alert.translation_for(wanted)),
                        None => alert,
                    };
                    if let Ok(json) = serde_json::to_vec(&alert) {
                        plan.push(Outbound::Alert(json.into()));
                        alerts += 1;
                    }
                }
            }
            AlertEvent::Cancelled {
                alert_id,
                cancelled_at,
                reason,
                org,
            } => plan.push(Outbound::Control {
                text: ServerMessage::AlertCancelled {
                    alert_id,
                    cancelled_at,
                    reason,
                    org,
                }
                .to_json(),
                close: false,
            }),
        }
    }
    let mut skip = alerts.saturating_sub(limit);
    plan.retain(|outbound| {
        let dropped = skip > 0 && matches!(outbound, Outbound::Alert(_));
        if dropped {
            skip -= 1;
        }
        !dropped
    });
    plan
}

/// The pause before attempt `attempt + 1` (the first attempt is 1): doubling,
/// and spread by the device's id, so that devices that failed together do
/// not all try again at the same moment.
fn retry_pause(attempt: u32, device_id: Uuid) -> Duration {
    let full = FIRST_RETRY_PAUSE
        .saturating_mul(1 << attempt.saturating_sub(1).min(16))
        .min(MAX_RETRY_PAUSE);
    full.mul_f64(0.5 + (device_id.as_u128() % 1000) as f64 / 2000.0)
}

/// Runs `read` until it succeeds. None if the connection went away first.
async fn read_until_ok<T, F, Fut>(
    failures: &Counter,
    device_id: Uuid,
    what: &'static str,
    sender: &mpsc::Sender<Outbound>,
    mut read: F,
) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, AppError>>,
{
    let mut attempt = 0u32;
    loop {
        attempt = attempt.saturating_add(1);
        let error = match tokio::time::timeout(READ_TIMEOUT, read()).await {
            Ok(Ok(value)) => return Some(value),
            Ok(Err(e)) => e.to_string(),
            Err(_) => format!("no answer within {} s", READ_TIMEOUT.as_secs()),
        };
        failures.inc();
        let pause = retry_pause(attempt, device_id);
        tracing::warn!(%device_id, what, attempt, %error, retry_in = ?pause, "replay read failed");
        tokio::select! {
            _ = sender.closed() => return None,
            _ = tokio::time::sleep(pause) => {}
        }
    }
}

/// Replays the alerts a device missed and tells it when that is done. Runs as
/// its own task; it ends quietly if the connection goes away.
pub async fn run_replay(
    state: WorkerState,
    device_id: Uuid,
    auth: Authorized,
    connected_at: DateTime<Utc>,
    sender: mpsc::Sender<Outbound>,
) {
    let started = Instant::now();
    let failures = &state.replay_metrics.replay_failures;
    let cursor = read_until_ok(failures, device_id, "cursor", &sender, || {
        state.ack_cursors.get(device_id)
    });
    let Some(cursor) = cursor.await else { return };
    // Read once and kept: an alert that arrives live and is acknowledged
    // while the stream is being retried moves the stored cursor past the
    // ones still missing.
    let since = cursor.unwrap_or_else(|| connected_at - no_cursor_window());

    let stored = read_until_ok(failures, device_id, "stored alerts", &sender, || {
        infra::nats::replay_alerts_where(
            &state.nats,
            &auth.shard_prefix,
            since,
            MAX_STREAM_READ,
            |event| event.is_for(auth.org.as_deref()),
        )
    });
    let Some(stored) = stored.await else { return };

    let plan = plan_replay(
        stored,
        &auth.location,
        auth.language.as_deref(),
        connected_at,
        Utc::now(),
        state.config.replay_max_alerts,
    );
    let mut replayed = 0usize;
    for outbound in plan {
        let is_alert = matches!(outbound, Outbound::Alert(_));
        match tokio::time::timeout(SEND_WAIT, sender.send(outbound)).await {
            Ok(Ok(())) => replayed += usize::from(is_alert),
            // the connection is gone, or the device is not reading
            _ => {
                state.replay_metrics.replay_failures.inc();
                return;
            }
        }
    }

    let done = ServerMessage::ReplayComplete { replayed }.to_json();
    let _ = sender
        .send(Outbound::Control {
            text: done,
            close: false,
        })
        .await;
    state.replay_metrics.replays.inc();
    state
        .replay_metrics
        .replay_duration
        .observe_duration(started.elapsed());
    state.replay_metrics.replayed_alerts.add(replayed as u64);
    if replayed > 0 {
        tracing::info!(%device_id, replayed, "replayed missed alerts");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection_registry::ConnectionRegistry;
    use bytes::Bytes;
    use domain::AlertSeverity;

    fn loc(lat: f64, lon: f64) -> Location {
        Location::new(lat, lon).unwrap()
    }

    fn alert_at(lat: f64, lon: f64, created_at: DateTime<Utc>, title: &str) -> Alert {
        let mut alert = Alert::new(
            loc(lat, lon),
            8_000.0,
            AlertSeverity::Critical,
            title.into(),
            "m".into(),
        )
        .unwrap();
        alert.created_at = created_at;
        alert
    }

    /// The title of each alert and the word "cancelled" for a cancellation.
    fn titles(plan: &[Outbound]) -> Vec<String> {
        plan.iter()
            .map(|outbound| match outbound {
                Outbound::Alert(p) => serde_json::from_slice::<Alert>(p).unwrap().title,
                Outbound::Control { text, close: false } if text.contains("alert_cancelled") => {
                    "cancelled".into()
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    /// Plans for a device at the usual place that connected now.
    fn plan(alerts: Vec<Alert>, connected_at: DateTime<Utc>, limit: usize) -> Vec<Outbound> {
        plan_replay(
            alerts.into_iter().map(AlertEvent::Alert).collect(),
            &loc(24.8607, 67.0011),
            None,
            connected_at,
            connected_at,
            limit,
        )
    }

    #[test]
    fn a_replayed_alert_is_in_the_device_s_language() {
        let now = Utc::now();
        let text = domain::Translation {
            title: "urdu".into(),
            message: "m".into(),
        };
        let alert = alert_at(24.8607, 67.0011, now - ChronoDuration::seconds(9), "main")
            .with_translations(Some("en"), [("ur".to_string(), text)].into())
            .unwrap();
        let replayed = |language: Option<&str>| {
            let events = vec![AlertEvent::Alert(alert.clone())];
            let plan = plan_replay(events, &loc(24.8607, 67.0011), language, now, now, 10);
            match &plan[..] {
                [Outbound::Alert(p)] => serde_json::from_slice::<Alert>(p).unwrap(),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(replayed(Some("ur-pk")), alert.in_translation(Some("ur")));
        assert_eq!(replayed(Some("fr")), alert.in_translation(None));
        assert_eq!(replayed(None), alert);
    }

    fn revise(alert: &Alert, revision: u32, title: &str) -> Alert {
        Alert {
            title: title.into(),
            revision,
            updated_at: Some(alert.created_at + ChronoDuration::seconds(revision as i64)),
            ..alert.clone()
        }
    }

    fn cancel(alert: &Alert) -> AlertEvent {
        AlertEvent::Cancelled {
            alert_id: alert.id.0,
            cancelled_at: alert.created_at + ChronoDuration::seconds(30),
            reason: None,
            org: None,
        }
    }

    #[test]
    fn only_the_newest_revision_is_replayed_and_only_once() {
        let now = Utc::now();
        let a = alert_at(24.8607, 67.0011, now - ChronoDuration::minutes(3), "a1");
        let b = alert_at(24.8607, 67.0011, now - ChronoDuration::minutes(2), "b1");
        let (a2, a3) = (revise(&a, 2, "a2"), revise(&a, 3, "a3"));
        // Revisions can be stored out of order, and one can be stored twice.
        let stored = vec![a, a3.clone(), a2, b, a3];
        assert_eq!(titles(&plan(stored, now, 50)), ["a3", "b1"]);
    }

    #[test]
    fn expired_alerts_are_not_replayed_unless_an_update_extended_them() {
        let now = Utc::now();
        let make = |title: &str, secs: i64| {
            alert_at(24.8607, 67.0011, now - ChronoDuration::minutes(3), title)
                .expiring_in(secs)
                .unwrap()
        };
        let extended = make("short", 60);
        let mut longer = revise(&extended, 2, "extended");
        longer.expires_at = Some(now + ChronoDuration::minutes(5));
        let stored = vec![make("over", 179), make("on", 181), extended, longer];
        assert_eq!(titles(&plan(stored, now, 50)), ["on", "extended"]);
    }

    #[test]
    fn a_cancelled_alert_is_replaced_by_its_cancellation() {
        let now = Utc::now();
        let at = now - ChronoDuration::minutes(3);
        let a = alert_at(24.8607, 67.0011, at, "a");
        let b = alert_at(24.8607, 67.0011, at, "b");
        let seen_before = alert_at(24.8607, 67.0011, at, "seen before going offline");
        let events = vec![
            AlertEvent::Alert(a.clone()),
            cancel(&a),
            // An update that crossed the cancellation changes nothing.
            AlertEvent::Alert(revise(&a, 2, "late")),
            cancel(&seen_before),
            AlertEvent::Alert(b),
        ];
        let plan = plan_replay(events, &loc(24.8607, 67.0011), None, now, now, 1);
        // The limit is about alerts, not cancellations.
        assert_eq!(titles(&plan), ["cancelled", "cancelled", "b"]);
    }

    #[test]
    fn retries_slow_down_and_are_spread_out() {
        let full = |attempt| retry_pause(attempt, Uuid::from_u128(999));
        let half = |attempt| retry_pause(attempt, Uuid::from_u128(1000));
        assert_eq!(half(1), FIRST_RETRY_PAUSE / 2);
        assert_eq!(half(3), FIRST_RETRY_PAUSE * 2);
        for attempt in [1, 2, 3, 10, 40, u32::MAX] {
            assert!(full(attempt) > half(attempt));
            assert!(full(attempt) <= MAX_RETRY_PAUSE);
        }
        assert_eq!(half(u32::MAX), MAX_RETRY_PAUSE / 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_read_is_tried_again_until_the_connection_ends() {
        let failures = Counter::default();
        let (sender, receiver) = mpsc::channel(1);
        let mut calls = 0;
        let value = read_until_ok(&failures, Uuid::nil(), "test", &sender, || {
            calls += 1;
            let call = calls;
            async move {
                match call {
                    1 => Err(AppError::Messaging("no leader".into())),
                    2 => std::future::pending().await, // never answers
                    n => Ok(n),
                }
            }
        })
        .await;
        assert_eq!(value, Some(3));
        assert_eq!(failures.get(), 2);

        drop(receiver);
        let gone: Option<()> = read_until_ok(&failures, Uuid::nil(), "test", &sender, || async {
            Err(AppError::Messaging("still down".into()))
        })
        .await;
        assert_eq!(gone, None);
    }

    #[test]
    fn replay_keeps_alerts_inside_the_circle_and_not_from_the_future() {
        let connected_at = Utc::now();
        let alerts = vec![
            alert_at(
                24.8607,
                67.0011,
                connected_at - ChronoDuration::minutes(3),
                "inside-old",
            ),
            // ~28 km away: outside an 8 km circle
            alert_at(
                25.1100,
                67.0011,
                connected_at - ChronoDuration::minutes(2),
                "outside",
            ),
            alert_at(
                24.8650,
                67.0050,
                connected_at + ChronoDuration::seconds(3),
                "inside-overlap",
            ),
            // created well after connecting: it arrives live, not by replay
            alert_at(
                24.8607,
                67.0011,
                connected_at + ChronoDuration::seconds(60),
                "inside-live",
            ),
        ];

        assert_eq!(
            titles(&plan(alerts, connected_at, 50)),
            ["inside-old", "inside-overlap"]
        );
    }

    #[test]
    fn replay_keeps_the_newest_when_there_are_too_many() {
        let connected_at = Utc::now();
        let alerts: Vec<Alert> = (0..5)
            .map(|i| {
                alert_at(
                    24.8607,
                    67.0011,
                    connected_at - ChronoDuration::minutes(10 - i),
                    &format!("a{i}"),
                )
            })
            .collect();

        assert_eq!(
            titles(&plan(alerts, connected_at, 2)),
            ["a3", "a4"],
            "the newest two, oldest first"
        );
    }

    #[test]
    fn replayed_payloads_are_the_alerts_own_json() {
        let connected_at = Utc::now();
        let alert = alert_at(
            24.8607,
            67.0011,
            connected_at - ChronoDuration::minutes(1),
            "x",
        );
        let expected = serde_json::to_vec(&alert).unwrap();
        let sent = plan(vec![alert], connected_at, 10);
        assert_eq!(sent, [Outbound::Alert(Bytes::from(expected))]);
    }

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000 + secs, 0).unwrap()
    }

    #[test]
    fn the_first_ack_is_written_immediately() {
        let mut b = AckBatcher::new(Duration::from_secs(1));
        let now = Instant::now();
        assert_eq!(b.offer(t(10), t(20), now), AckOutcome::Write(t(10)));
        assert_eq!(b.take_pending(), None);
    }

    #[test]
    fn acks_inside_the_interval_are_buffered_and_the_latest_wins() {
        let mut b = AckBatcher::new(Duration::from_secs(1));
        let start = Instant::now();
        assert_eq!(b.offer(t(10), t(20), start), AckOutcome::Write(t(10)));
        assert_eq!(
            b.offer(t(11), t(20), start + Duration::from_millis(100)),
            AckOutcome::Buffered
        );
        assert_eq!(
            b.offer(t(13), t(20), start + Duration::from_millis(200)),
            AckOutcome::Buffered
        );
        assert_eq!(
            b.offer(t(12), t(20), start + Duration::from_millis(300)),
            AckOutcome::Buffered
        );
        // after the interval the highest buffered value is written
        assert_eq!(
            b.offer(t(14), t(20), start + Duration::from_millis(1_200)),
            AckOutcome::Write(t(14))
        );
    }

    #[test]
    fn an_older_ack_never_moves_the_pending_value_backwards() {
        let mut b = AckBatcher::new(Duration::from_secs(1));
        let start = Instant::now();
        b.offer(t(10), t(20), start);
        b.offer(t(15), t(20), start + Duration::from_millis(10));
        b.offer(t(12), t(20), start + Duration::from_millis(20));
        assert_eq!(b.take_pending(), Some(t(15)));
    }

    #[test]
    fn an_ack_from_the_future_is_ignored() {
        let mut b = AckBatcher::new(Duration::from_secs(1));
        let now = Instant::now();
        assert_eq!(b.offer(t(1_000), t(20), now), AckOutcome::Ignored);
        assert_eq!(b.take_pending(), None);
        // slightly ahead (clock drift) is fine
        assert_eq!(b.offer(t(50), t(20), now), AckOutcome::Write(t(50)));
    }

    #[test]
    fn what_is_still_pending_can_be_taken_when_the_connection_ends() {
        let mut b = AckBatcher::new(Duration::from_secs(1));
        let start = Instant::now();
        b.offer(t(10), t(20), start);
        assert_eq!(
            b.offer(t(11), t(20), start + Duration::from_millis(10)),
            AckOutcome::Buffered
        );
        assert_eq!(b.take_pending(), Some(t(11)));
        assert_eq!(b.take_pending(), None);
    }

    #[test]
    fn a_sender_is_only_given_for_the_current_connection() {
        let registry = ConnectionRegistry::new();
        let device = Uuid::new_v4();
        let first = registry.register(device, "tkrt", loc(24.86, 67.0));
        assert!(registry.sender_for(&device, first.conn_id).is_some());
        assert!(registry.sender_for(&device, first.conn_id + 100).is_none());
        assert!(registry
            .sender_for(&Uuid::new_v4(), first.conn_id)
            .is_none());

        let second = registry.register(device, "tkrt", loc(24.86, 67.0));
        assert!(
            registry.sender_for(&device, first.conn_id).is_none(),
            "the replaced connection no longer gets one"
        );
        assert!(registry.sender_for(&device, second.conn_id).is_some());

        registry.deregister(&device, second.conn_id);
        assert!(registry.sender_for(&device, second.conn_id).is_none());
    }
}
