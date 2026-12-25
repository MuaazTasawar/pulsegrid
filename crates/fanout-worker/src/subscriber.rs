use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::Bytes;
use domain::{Alert, AlertEvent, DeliveryKind, DeliveryTelemetry, ServerMessage};
use futures_util::StreamExt;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use crate::catch_up::{self, Seen};
use crate::connection_registry::{BroadcastResult, ConnectionRegistry};
use crate::WorkerState;

/// How long the per-alert delivery numbers stay readable in Redis.
const STATS_TTL_SECS: u64 = 7 * 24 * 3600;

/// How often a quiet shard checks whether the connection to NATS was lost.
const CONNECTION_CHECK: Duration = Duration::from_millis(500);

/// The pause between two missed alerts. All at once they could overflow the
/// devices' queues, and be lost after all.
const MISSED_PAUSE: Duration = Duration::from_millis(20);

/// The outcome of fanning one alert (or the cancellation of one) out to the
/// local sockets of one shard.
pub struct Fanout {
    pub event: AlertEvent,
    pub result: BroadcastResult,
    pub duration: Duration,
}

impl Fanout {
    pub fn kind(&self) -> DeliveryKind {
        match &self.event {
            AlertEvent::Alert(alert) if alert.is_update() => DeliveryKind::Update,
            AlertEvent::Alert(_) => DeliveryKind::Alert,
            AlertEvent::Cancelled { .. } => DeliveryKind::Cancellation,
        }
    }

    pub fn alert_id(&self) -> uuid::Uuid {
        match &self.event {
            AlertEvent::Alert(alert) => alert.id.0,
            AlertEvent::Cancelled { alert_id, .. } => *alert_id,
        }
    }
}

/// Parses a message once and queues it to the local sockets of the shard: an
/// alert (or a new revision of one) as the raw bytes, to those inside its
/// circle; a cancellation as a text frame, to all of them.
pub fn fanout(
    registry: &ConnectionRegistry,
    shard_prefix: &str,
    payload: Bytes,
) -> Result<Fanout, serde_json::Error> {
    let event = AlertEvent::parse(&payload)?;
    let started = Instant::now();
    let result = match &event {
        AlertEvent::Alert(alert) => registry.broadcast_to_shard(shard_prefix, alert, &payload),
        AlertEvent::Cancelled {
            alert_id,
            cancelled_at,
            reason,
            org,
        } => {
            let text = ServerMessage::AlertCancelled {
                alert_id: *alert_id,
                cancelled_at: *cancelled_at,
                reason: reason.clone(),
                org: org.clone(),
            }
            .to_json();
            registry.send_text_to_shard(shard_prefix, org.as_deref(), &text)
        }
    };
    Ok(Fanout {
        event,
        result,
        duration: started.elapsed(),
    })
}

/// Subscribes to `alerts.geo.<prefix>` and keeps the subscription alive
/// (resubscribing if it ever ends) until the task is aborted, which is how a
/// shard that moved to another worker is let go. `ready` is told once the
/// first subscription is live. After a lost connection it also sends what
/// was published meanwhile (see [`crate::catch_up`]).
pub async fn run_shard(
    state: WorkerState,
    prefix: String,
    mut ready: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let subject = Alert::nats_subject_for_prefix(&prefix);
    let mut shard = Shard {
        seen: Seen::new(chrono::Utc::now()),
        connections: catch_up::connection_count(&state),
        reads: JoinSet::new(),
        missed: VecDeque::new(),
        state,
        prefix,
    };
    let (state, prefix) = (shard.state.clone(), shard.prefix.clone());
    loop {
        match state.nats.subscribe(subject.clone()).await {
            Ok(mut subscription) => {
                // Counted while live; the guard also uncounts it when the
                // task is aborted mid-subscription.
                let _up = state.health.subscription_guard();
                if let Some(tx) = ready.take() {
                    let _ = tx.send(());
                }
                tracing::info!(shard = %prefix, %subject, "subscribed to alerts");
                let mut check = tokio::time::interval(CONNECTION_CHECK);
                check.set_missed_tick_behavior(MissedTickBehavior::Delay);
                let mut pace = tokio::time::interval(MISSED_PAUSE);
                pace.set_missed_tick_behavior(MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        message = subscription.next() => {
                            let Some(message) = message else { break };
                            shard.check_connection();
                            shard.on_live(message.payload);
                        }
                        Some(Ok(events)) = shard.reads.join_next() => shard.missed.extend(events),
                        _ = pace.tick(), if !shard.missed.is_empty() => shard.send_next_missed(),
                        _ = check.tick() => shard.check_connection(),
                    }
                }
                tracing::warn!(shard = %prefix, "alert subscription ended; resubscribing");
                shard.catch_up();
            }
            Err(e) => {
                tracing::warn!(shard = %prefix, error = ?e, "could not subscribe; retrying");
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// One shard's subscription: what it has seen, and the reads of what it
/// missed that are under way (they stop with it).
struct Shard {
    state: WorkerState,
    prefix: String,
    seen: Seen,
    connections: u64,
    reads: JoinSet<Vec<AlertEvent>>,
    /// Read, and waiting to be sent.
    missed: VecDeque<AlertEvent>,
}

impl Shard {
    /// Catches up if the connection was lost since the last look. Called
    /// before each live message too, so that the first one to arrive on a
    /// new connection cannot hide the missed ones before it.
    fn check_connection(&mut self) {
        let now = catch_up::connection_count(&self.state);
        if now != self.connections {
            self.connections = now;
            self.catch_up();
        }
    }

    fn catch_up(&mut self) {
        let since = self.seen.resume_from();
        for after in catch_up::READS_AFTER {
            self.reads.spawn(catch_up::read_missed(
                self.state.clone(),
                self.prefix.clone(),
                since,
                after,
            ));
        }
    }

    fn on_live(&mut self, payload: Bytes) {
        if let Some(event) = on_alert(&self.state, &self.prefix, payload) {
            self.seen.insert(&event);
        }
    }

    /// Sends the next stored message that was not seen and still applies.
    fn send_next_missed(&mut self) {
        let now = chrono::Utc::now();
        while let Some(event) = self.missed.pop_front() {
            let expired = matches!(&event, AlertEvent::Alert(a) if a.is_expired(now));
            if !self.seen.insert(&event) || expired {
                continue;
            }
            let Some(payload) = catch_up::to_payload(&event) else {
                continue;
            };
            tracing::info!(shard = %self.prefix, at = %event.at(), "sending an alert missed without NATS");
            on_alert(&self.state, &self.prefix, payload);
            self.state.metrics.alerts_caught_up.inc(&self.prefix);
            return;
        }
    }
}

/// Fans one message out and reports it. None if it is not an alert message.
fn on_alert(state: &WorkerState, prefix: &str, payload: Bytes) -> Option<AlertEvent> {
    let metrics = &state.metrics;
    let fanout = match fanout(&state.registry, prefix, payload) {
        Ok(f) => f,
        Err(e) => {
            metrics.alerts_invalid.inc();
            tracing::warn!(shard = %prefix, error = %e, "ignoring an alert message that is not valid JSON");
            return None;
        }
    };

    let r = fanout.result;
    let kind = fanout.kind();
    let alert_id = fanout.alert_id();
    if kind == DeliveryKind::Cancellation {
        metrics.cancellations_delivered.add(r.delivered as u64);
    } else {
        metrics.alerts_received.inc(prefix);
        metrics.alerts_delivered.add(prefix, r.delivered as u64);
        metrics
            .alerts_filtered_out
            .add(prefix, r.filtered_out as u64);
    }
    // A full queue is worth knowing about whatever did not fit in it.
    metrics.alerts_dropped.add(prefix, r.dropped as u64);
    metrics.broadcast_duration.observe_duration(fanout.duration);
    // A worker clock behind the coordinator's would make this negative.
    let lag = (chrono::Utc::now() - fanout.event.at())
        .to_std()
        .unwrap_or_default();
    metrics.delivery_lag.observe_duration(lag);
    tracing::info!(
        shard = %prefix,
        %alert_id,
        ?kind,
        delivered = r.delivered,
        dropped = r.dropped,
        filtered_out = r.filtered_out,
        broadcast_duration_us = fanout.duration.as_micros() as u64,
        "alert fanned out to shard"
    );

    // Reporting must never slow the fanout loop down.
    let state = state.clone();
    let prefix = prefix.to_string();
    let event = fanout.event;
    let org = event.org().map(str::to_owned);
    tokio::spawn(async move {
        // The stored numbers are about the alert as first sent. Adding its
        // updates would count the same devices again.
        if kind == DeliveryKind::Alert {
            if let Err(e) = state
                .stats
                .record(
                    alert_id,
                    &prefix,
                    r.delivered as u64,
                    r.dropped as u64,
                    r.filtered_out as u64,
                    STATS_TTL_SECS,
                )
                .await
            {
                tracing::warn!(error = ?e, "could not record delivery stats");
            }
        }
        let telemetry = DeliveryTelemetry {
            alert_id,
            kind,
            shard_prefix: prefix,
            org,
            delivered: r.delivered,
            dropped: r.dropped,
            filtered_out: r.filtered_out,
            broadcast_duration_us: fanout.duration.as_micros() as u64,
            worker_id: state.config.instance_id.clone(),
            at: chrono::Utc::now(),
        };
        if let Err(e) = infra::nats::publish_telemetry(&state.nats, &telemetry).await {
            tracing::debug!(error = ?e, "could not publish delivery telemetry");
        }
    });
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection_registry::Outbound;
    use domain::device::Location;
    use domain::AlertSeverity;
    use uuid::Uuid;

    fn alert_bytes(radius: f64) -> Bytes {
        let alert = Alert::new(
            Location::new(24.8607, 67.0011).unwrap(),
            radius,
            AlertSeverity::Warning,
            "t".into(),
            "m".into(),
        )
        .unwrap();
        Bytes::from(serde_json::to_vec(&alert).unwrap())
    }

    #[test]
    fn a_valid_alert_is_fanned_out_with_counts() {
        let reg = ConnectionRegistry::new();
        let mut inside = reg
            .register(
                Uuid::new_v4(),
                "tkrt",
                Location::new(24.8607, 67.0011).unwrap(),
            )
            .receiver;
        let mut outside = reg
            .register(Uuid::new_v4(), "tkrt", Location::new(25.5, 67.0).unwrap())
            .receiver;

        let payload = alert_bytes(5_000.0);
        let f = fanout(&reg, "tkrt", payload.clone()).unwrap();

        assert_eq!(
            f.result,
            BroadcastResult {
                delivered: 1,
                dropped: 0,
                filtered_out: 1
            }
        );
        // devices receive the original bytes, untouched
        assert_eq!(inside.try_recv().unwrap(), Outbound::Alert(payload));
        assert!(outside.try_recv().is_err());
    }

    #[test]
    fn an_update_goes_to_the_circle_and_a_cancellation_to_the_whole_shard() {
        let reg = ConnectionRegistry::new();
        let connect = |shard: &str, lat: f64| {
            reg.register(Uuid::new_v4(), shard, Location::new(lat, 67.0011).unwrap())
                .receiver
        };
        let mut inside = connect("tkrt", 24.8607);
        let mut outside = connect("tkrt", 25.2);
        let mut elsewhere = connect("tkrw", 24.8607);

        let mut alert: Alert = serde_json::from_slice(&alert_bytes(5_000.0)).unwrap();
        alert.revision = 2;
        alert.updated_at = Some(chrono::Utc::now());
        let update = Bytes::from(serde_json::to_vec(&alert).unwrap());
        let f = fanout(&reg, "tkrt", update.clone()).unwrap();
        assert_eq!(f.kind(), DeliveryKind::Update);
        assert_eq!((f.result.delivered, f.result.filtered_out), (1, 1));
        assert_eq!(inside.try_recv().unwrap(), Outbound::Alert(update));

        let text = ServerMessage::AlertCancelled {
            alert_id: alert.id.0,
            cancelled_at: chrono::Utc::now(),
            reason: Some("false alarm".into()),
            org: None,
        }
        .to_json();
        let f = fanout(&reg, "tkrt", Bytes::from(text.clone())).unwrap();
        assert_eq!(f.kind(), DeliveryKind::Cancellation);
        assert_eq!(f.alert_id(), alert.id.0);
        assert_eq!(f.result.delivered, 2);
        for rx in [&mut inside, &mut outside] {
            let expected = Outbound::Control {
                text: text.clone(),
                close: false,
            };
            assert_eq!(rx.try_recv().unwrap(), expected);
        }
        assert!(elsewhere.try_recv().is_err());
    }

    #[test]
    fn garbage_is_rejected_without_touching_any_socket() {
        let reg = ConnectionRegistry::new();
        let mut rx = reg
            .register(
                Uuid::new_v4(),
                "tkrt",
                Location::new(24.8607, 67.0011).unwrap(),
            )
            .receiver;
        assert!(fanout(&reg, "tkrt", Bytes::from_static(b"not json")).is_err());
        assert!(fanout(&reg, "tkrt", Bytes::from_static(b"{}")).is_err());
        assert!(rx.try_recv().is_err());
    }
}
