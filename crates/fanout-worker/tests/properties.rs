//! Property tests for the worker's pure logic: acknowledgement batching and
//! replay planning. Each test states a rule and proptest checks it against
//! random inputs.

use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use domain::{Alert, AlertEvent, AlertId, AlertSeverity, Location};
use fanout_worker::connection_registry::Outbound;
use fanout_worker::replay::{plan_replay, AckBatcher, AckOutcome};
use proptest::prelude::*;

fn base_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

/// One acknowledgement: how old (or how far ahead of the wall clock) the
/// acknowledged alert is, and how much monotonic time passed before it.
fn ack() -> impl Strategy<Value = (i64, u64)> {
    (
        prop_oneof![
            8 => -3_600i64..=0,      // a past alert, the normal case
            1 => 1i64..=59,          // slightly ahead: clock skew, accepted
            1 => 61i64..=100_000,    // far in the future: must be ignored
        ],
        0u64..3_000,
    )
}

proptest! {
    /// Batching never loses an acknowledgement: the newest accepted value is
    /// always written, either at once or when the connection ends. Values
    /// claiming to be more than a minute in the future are never written.
    #[test]
    fn batching_never_loses_the_newest_acknowledgement(
        acks in proptest::collection::vec(ack(), 1..60),
        interval_ms in 0u64..2_000,
    ) {
        let mut batcher = AckBatcher::new(Duration::from_millis(interval_ms));
        let wall = base_time();
        let mut now = Instant::now();
        let mut newest_accepted: Option<DateTime<Utc>> = None;
        let mut newest_written: Option<DateTime<Utc>> = None;

        for (offset_secs, gap_ms) in acks {
            now += Duration::from_millis(gap_ms);
            let ts = wall + ChronoDuration::seconds(offset_secs);
            match batcher.offer(ts, wall, now) {
                AckOutcome::Ignored => prop_assert!(offset_secs > 60, "{offset_secs}s ignored"),
                outcome => {
                    prop_assert!(offset_secs <= 60, "{offset_secs}s in the future was accepted");
                    newest_accepted = newest_accepted.max(Some(ts));
                    if let AckOutcome::Write(value) = outcome {
                        // What is written is at least what was just offered.
                        prop_assert!(value >= ts);
                        newest_written = newest_written.max(Some(value));
                    }
                }
            }
        }
        newest_written = newest_written.max(batcher.take_pending());
        prop_assert_eq!(newest_written, newest_accepted);
    }

    /// With a zero interval every accepted acknowledgement is written at once.
    #[test]
    fn without_an_interval_every_ack_is_written(acks in proptest::collection::vec(-3_600i64..=0, 1..30)) {
        let mut batcher = AckBatcher::new(Duration::ZERO);
        let now = Instant::now();
        for offset in acks {
            let ts = base_time() + ChronoDuration::seconds(offset);
            prop_assert_eq!(batcher.offer(ts, base_time(), now), AckOutcome::Write(ts));
        }
        prop_assert_eq!(batcher.take_pending(), None);
    }

    /// Replay sends exactly the newest `limit` alerts whose circle contains
    /// the device and that were created before the connection, oldest first.
    #[test]
    fn replay_sends_the_newest_matching_alerts_in_order(
        alerts in proptest::collection::vec(
            (
                // created this many seconds before (negative) or well after
                // (positive) the connection
                prop_oneof![4 => -3_600i64..=-1, 1 => 60i64..=3_600],
                // the device is inside the circle or clearly outside it
                any::<bool>(),
            ),
            0..40,
        ),
        limit in 0usize..20,
    ) {
        let connected_at = base_time();
        let device = Location::new(24.8607, 67.0011).unwrap();
        let far = Location::new(24.0, 66.0).unwrap(); // about 140 km away
        let mut stored: Vec<Alert> = alerts
            .iter()
            .enumerate()
            .map(|(i, (offset, near))| Alert {
                id: AlertId(uuid::Uuid::from_u128(i as u128 + 1)),
                center: if *near { device } else { far },
                radius_meters: 5_000.0,
                polygon: None,
                polygons: None,
                language: None,
                translations: Default::default(),
                severity: AlertSeverity::Info,
                title: format!("alert {i}"),
                message: "m".into(),
                created_at: connected_at + ChronoDuration::seconds(*offset),
                expires_at: None,
                revision: 1,
                updated_at: None,
                org: None,
            })
            .collect();
        // The stream hands alerts over oldest first.
        stored.sort_by_key(|a| a.created_at);

        let eligible: Vec<AlertId> = stored
            .iter()
            .filter(|a| a.created_at < connected_at && a.contains(&device))
            .map(|a| a.id)
            .collect();
        let expected = &eligible[eligible.len().saturating_sub(limit)..];

        let events = stored.into_iter().map(AlertEvent::Alert).collect();
        let sent: Vec<AlertId> = plan_replay(events, &device, None, connected_at, connected_at, limit)
            .iter()
            .map(|outbound| match outbound {
                Outbound::Alert(bytes) => {
                    serde_json::from_slice::<Alert>(bytes).expect("an alert").id
                }
                other => panic!("only alerts were stored, got {other:?}"),
            })
            .collect();
        prop_assert_eq!(&sent[..], expected);
    }
}
