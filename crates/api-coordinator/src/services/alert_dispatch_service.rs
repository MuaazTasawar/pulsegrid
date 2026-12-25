use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use domain::{Alert, AlertId, AppError, Scope, ServerMessage};
use futures_util::future::BoxFuture;
use futures_util::stream::{self, StreamExt};
use infra::db::{
    AlertChanges, AlertRecord, AlertRepository, AlertStatus, DeliveryRecord, DeviceRepository,
    DueAlert, ShardCounts,
};
use infra::redis::AlertStats;
use infra::AlertStatsStore;
use serde::Serialize;
use tokio::task::JoinHandle;

use crate::metrics::Metrics;

/// How many shards are published to (or counted) at the same time. Below the
/// database pool size, so a large alert cannot starve other requests.
pub const MAX_PARALLEL_SHARDS: usize = 16;

/// How often every coordinator looks for scheduled alerts that are due. A
/// scheduled alert goes out at most about this long after its time.
pub const SCHEDULE_POLL: Duration = Duration::from_secs(1);
/// How long a claimed alert is hidden from other coordinators. If the one
/// that claimed it stops while sending, another sends it after this.
const SEND_LEASE_SECS: i64 = 60;
/// How long to wait before trying shards that failed again.
const SEND_RETRY_SECS: i64 = 5;
/// Scheduled alerts taken in one claim.
const SEND_BATCH: i64 = 20;

/// Where alert payloads go. The real implementation writes to JetStream;
/// tests plug in a fake to exercise partial failures.
pub trait AlertPublisher: Send + Sync {
    fn publish<'a>(
        &'a self,
        subject: &'a str,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<(), AppError>>;
}

/// Publishes through JetStream and waits for the server to confirm the alert
/// was stored (so it can be replayed to devices that reconnect later).
pub struct JetStreamPublisher {
    client: infra::nats::Client,
}

impl JetStreamPublisher {
    pub fn new(client: infra::nats::Client) -> Self {
        Self { client }
    }
}

impl AlertPublisher for JetStreamPublisher {
    fn publish<'a>(
        &'a self,
        subject: &'a str,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<(), AppError>> {
        Box::pin(async move {
            infra::nats::publish_durable(&self.client, subject, payload)
                .await
                .map(|_sequence| ())
        })
    }
}

/// Publishes `payload` to every shard, up to `MAX_PARALLEL_SHARDS` at a time.
/// One shard failing never stops the others; every shard appears exactly once
/// in the result.
pub async fn publish_to_shards(
    publisher: &dyn AlertPublisher,
    prefixes: &[String],
    payload: &[u8],
) -> Vec<(String, Result<(), AppError>)> {
    stream::iter(prefixes.iter().cloned())
        .map(|prefix| async move {
            let subject = Alert::nats_subject_for_prefix(&prefix);
            let result = publisher.publish(&subject, payload.to_vec()).await;
            (prefix, result)
        })
        .buffer_unordered(MAX_PARALLEL_SHARDS)
        .collect()
        .await
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShardDispatch {
    pub shard_prefix: String,
    /// Registered devices in the whole shard cell (about 39 x 19.5 km).
    pub devices_in_shard: i64,
    /// Registered devices inside the alert circle.
    pub devices_in_radius: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DispatchResult {
    pub alert_id: String,
    pub shards_targeted: usize,
    pub shards_published: usize,
    /// Registered devices inside the alert circle, in the shards that were
    /// published. This is an upper bound on live deliveries: devices that are
    /// offline are not reached live. See `GET /alerts/{id}` for what the
    /// workers actually delivered.
    pub devices_in_radius: i64,
    /// Registered devices in the whole of the published shard cells.
    pub devices_in_targeted_shards: i64,
    /// Deprecated alias of `devices_in_radius`, kept for existing clients.
    pub total_devices_notified: i64,
    pub per_shard: Vec<ShardDispatch>,
    /// Shards the alert could NOT be published to. When this is not empty the
    /// API answers 207: devices in those shards did not get the alert.
    pub failed_shards: Vec<String>,
}

impl DispatchResult {
    pub fn is_partial(&self) -> bool {
        !self.failed_shards.is_empty()
    }
}

/// Combines the per-shard outcomes into the response (sorted so the output
/// is stable).
pub fn summarize(
    alert_id: AlertId,
    shards_targeted: usize,
    mut published: Vec<ShardDispatch>,
    mut failed_shards: Vec<String>,
) -> DispatchResult {
    published.sort_by(|a, b| a.shard_prefix.cmp(&b.shard_prefix));
    failed_shards.sort();
    let devices_in_radius: i64 = published.iter().map(|s| s.devices_in_radius).sum();
    let devices_in_targeted_shards: i64 = published.iter().map(|s| s.devices_in_shard).sum();
    DispatchResult {
        alert_id: alert_id.0.to_string(),
        shards_targeted,
        shards_published: published.len(),
        devices_in_radius,
        devices_in_targeted_shards,
        total_devices_notified: devices_in_radius,
        per_shard: published,
        failed_shards,
    }
}

/// The answer to an alert scheduled for later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScheduleResult {
    pub alert_id: String,
    pub status: AlertStatus,
    pub send_at: DateTime<Utc>,
    /// The shards it will be published to when it is due.
    pub shards_targeted: usize,
}

/// What an update or a cancellation did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LifecycleResult {
    pub alert_id: String,
    pub status: AlertStatus,
    pub revision: u32,
    pub shards_targeted: usize,
    pub shards_published: usize,
    /// Shards that could NOT be told. When this is not empty the API answers
    /// 207; send the same request again to reach them.
    pub failed_shards: Vec<String>,
}

impl LifecycleResult {
    pub fn is_partial(&self) -> bool {
        !self.failed_shards.is_empty()
    }
}

/// An alert with its audit trail and the live delivery numbers.
#[derive(Debug, Serialize)]
pub struct AlertDetails {
    pub alert: AlertRecord,
    pub deliveries: Vec<DeliveryRecord>,
    /// What the fanout workers actually pushed to live sockets. None until a
    /// worker has reported (or if the report expired).
    pub live_stats: Option<AlertStats>,
}

#[derive(Clone)]
pub struct AlertDispatchService {
    alerts: AlertRepository,
    devices: DeviceRepository,
    stats: AlertStatsStore,
    publisher: Arc<dyn AlertPublisher>,
    metrics: Arc<Metrics>,
}

impl AlertDispatchService {
    pub fn new(
        alerts: AlertRepository,
        devices: DeviceRepository,
        stats: AlertStatsStore,
        publisher: Arc<dyn AlertPublisher>,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self {
            alerts,
            devices,
            stats,
            publisher,
            metrics,
        }
    }

    /// Publishes to every shard and sorts them by outcome, logging and
    /// counting the failures.
    async fn publish(&self, prefixes: &[String], payload: &[u8]) -> (Vec<String>, Vec<String>) {
        let outcomes = publish_to_shards(self.publisher.as_ref(), prefixes, payload).await;
        let mut published = Vec::new();
        let mut failed = Vec::new();
        for (prefix, outcome) in outcomes {
            match outcome {
                Ok(()) => published.push(prefix),
                Err(e) => {
                    tracing::error!(
                        shard = %prefix,
                        error = ?e,
                        "failed to publish to shard: devices there will NOT receive it"
                    );
                    self.metrics.alert_shard_failures.inc(&prefix);
                    failed.push(prefix);
                }
            }
        }
        failed.sort();
        self.metrics
            .alert_shards_published
            .add(published.len() as u64);
        if !failed.is_empty() {
            self.metrics.alerts_partial.inc();
        }
        (published, failed)
    }

    /// Publishes news about an alert to the shards the alert itself went to
    /// (its area never changes, so they are the same).
    async fn publish_change(
        &self,
        record: &AlertRecord,
        payload: &[u8],
    ) -> Result<LifecycleResult, AppError> {
        let prefixes = record.alert.target_shard_prefixes()?;
        let (published, failed_shards) = self.publish(&prefixes, payload).await;
        Ok(LifecycleResult {
            alert_id: record.alert.id.0.to_string(),
            status: record.status,
            revision: record.alert.revision,
            shards_targeted: prefixes.len(),
            shards_published: published.len(),
            failed_shards,
        })
    }

    /// The alert, if it is one the operator may see. Another organisation's
    /// is answered like one that does not exist. An alert never changes
    /// hands, so what is checked here still holds for what follows.
    async fn visible(&self, id: AlertId, scope: &Scope) -> Result<AlertRecord, AppError> {
        let record = self.alerts.get_alert(id).await?;
        if scope.covers(record.alert.org.as_deref()) {
            Ok(record)
        } else {
            Err(AppError::NotFound(format!("alert {}", id.0)))
        }
    }

    /// Changes an alert that still applies and sends the new revision to the
    /// devices inside its circle.
    pub async fn update(
        &self,
        id: AlertId,
        changes: AlertChanges,
        scope: &Scope,
    ) -> Result<LifecycleResult, AppError> {
        self.visible(id, scope).await?;
        let record = self.alerts.update_alert(id, &changes, Utc::now()).await?;
        if record.status == AlertStatus::Scheduled {
            // No device has it yet: the scheduler sends the changed alert.
            self.metrics.alerts_updated.inc();
            return not_published(&record);
        }
        let payload =
            serde_json::to_vec(&record.alert).map_err(|e| AppError::Internal(e.into()))?;
        let result = self.publish_change(&record, &payload).await?;
        self.metrics.alerts_updated.inc();
        Ok(result)
    }

    /// Cancels an alert and tells the devices in its shards.
    pub async fn cancel(
        &self,
        id: AlertId,
        reason: Option<&str>,
        scope: &Scope,
    ) -> Result<LifecycleResult, AppError> {
        self.visible(id, scope).await?;
        let now = Utc::now();
        let record = self.alerts.cancel_alert(id, reason, now).await?;
        if record.never_sent() {
            // Called off before it was due: there is no one to tell.
            self.metrics.alerts_cancelled.inc();
            return not_published(&record);
        }
        let message = ServerMessage::AlertCancelled {
            alert_id: id.0,
            cancelled_at: record.cancelled_at.unwrap_or(now),
            reason: record.cancel_reason.clone(),
            org: record.alert.org.clone(),
        };
        let result = self
            .publish_change(&record, message.to_json().as_bytes())
            .await?;
        self.metrics.alerts_cancelled.inc();
        Ok(result)
    }

    /// Saves a new alert and publishes it to every shard its area touches.
    pub async fn dispatch(&self, alert: Alert) -> Result<DispatchResult, AppError> {
        let started = Instant::now();

        // Resolve the shards before saving anything, so a request that cannot
        // be routed (for example a huge radius next to a pole) leaves no
        // orphan alert behind.
        let shard_prefixes = alert.target_shard_prefixes()?;
        self.alerts.insert_alert(&alert).await?;

        let payload = serde_json::to_vec(&alert).map_err(|e| AppError::Internal(e.into()))?;
        let (ok_prefixes, failed_shards) = self.publish(&shard_prefixes, &payload).await;

        let published = self.count_and_record(&alert, ok_prefixes).await;
        let result = summarize(alert.id, shard_prefixes.len(), published, failed_shards);

        self.metrics.alerts_dispatched.inc();
        self.metrics
            .alert_target_shards
            .observe(shard_prefixes.len() as f64);
        self.metrics
            .alert_dispatch_duration
            .observe_duration(started.elapsed());

        Ok(result)
    }

    /// Counts the registered devices inside the alert's area in each shard it
    /// was published to, and records the publish for `GET /alerts/{id}`.
    async fn count_and_record(&self, alert: &Alert, published: Vec<String>) -> Vec<ShardDispatch> {
        stream::iter(published)
            .map(|prefix| async move {
                let org = alert.org.as_deref();
                let counted = match alert.polygons() {
                    [] => {
                        self.devices
                            .count_in_shard_and_radius(&prefix, &alert.center, alert.radius_meters, org)
                            .await
                    }
                    parts => self.devices.count_in_shard_and_polygons(&prefix, parts, org).await,
                };
                let counts = match counted {
                    Ok(counts) => counts,
                    Err(e) => {
                        tracing::warn!(shard = %prefix, error = ?e, "published, but the device count failed; recording 0");
                        ShardCounts {
                            in_shard: 0,
                            in_radius: 0,
                        }
                    }
                };
                if let Err(e) = self
                    .alerts
                    .record_shard_delivery(alert.id, &prefix, counts)
                    .await
                {
                    tracing::error!(shard = %prefix, error = ?e, "alert published but the audit write failed");
                }
                ShardDispatch {
                    shard_prefix: prefix,
                    devices_in_shard: counts.in_shard,
                    devices_in_radius: counts.in_radius,
                }
            })
            .buffer_unordered(MAX_PARALLEL_SHARDS)
            .collect()
            .await
    }

    /// Saves an alert to be sent at its `created_at` (see
    /// `Alert::scheduled_for`). Nothing is published now.
    pub async fn schedule(&self, alert: Alert) -> Result<ScheduleResult, AppError> {
        // Resolved now, so an area that cannot be routed is refused at once
        // rather than failing when it is due.
        let shard_prefixes = alert.target_shard_prefixes()?;
        self.alerts
            .insert_scheduled(&alert, &shard_prefixes)
            .await?;
        self.metrics.alerts_scheduled.inc();
        Ok(ScheduleResult {
            alert_id: alert.id.0.to_string(),
            status: AlertStatus::Scheduled,
            send_at: alert.created_at,
            shards_targeted: shard_prefixes.len(),
        })
    }

    /// Sends the scheduled alerts that are due at `now`, and tries again the
    /// shards that failed before. Returns how many alerts it took.
    pub async fn send_due(&self, now: DateTime<Utc>) -> Result<usize, AppError> {
        let due = self
            .alerts
            .claim_due(now, chrono::Duration::seconds(SEND_LEASE_SECS), SEND_BATCH)
            .await?;
        let taken = due.len();
        stream::iter(due)
            .for_each_concurrent(4, |item| self.send_claimed(item))
            .await;
        Ok(taken)
    }

    /// Publishes a claimed alert, as it is now (an update may have come in
    /// since it was due), to the shards it has not reached yet.
    async fn send_claimed(&self, due: DueAlert) {
        let alert = &due.record.alert;
        let payload = match serde_json::to_vec(alert) {
            Ok(payload) => payload,
            Err(e) => {
                tracing::error!(alert_id = %alert.id.0, error = ?e, "scheduled alert cannot be encoded");
                return;
            }
        };
        let (published, failed) = self.publish(&due.shards, &payload).await;
        let published_count = published.len();
        self.count_and_record(alert, published).await;
        let retry_at = Utc::now() + chrono::Duration::seconds(SEND_RETRY_SECS);
        if let Err(e) = self.alerts.finish_send(alert.id, &failed, retry_at).await {
            // The lease runs out and the alert is sent again: devices
            // de-duplicate by id, so a repeat is harmless and a loss is not.
            tracing::warn!(alert_id = %alert.id.0, error = ?e, "scheduled alert sent, but recording it failed; it will be sent again");
            return;
        }
        if failed.is_empty() {
            self.metrics.scheduled_alerts_sent.inc();
            tracing::info!(alert_id = %alert.id.0, shards = published_count, "scheduled alert sent");
        } else {
            tracing::warn!(
                alert_id = %alert.id.0,
                failed_shards = ?failed,
                retry_in_secs = SEND_RETRY_SECS,
                "scheduled alert not published to every shard; trying those again"
            );
        }
    }

    /// Runs `send_due` every `SCHEDULE_POLL` on this coordinator. Every
    /// coordinator runs one; the database makes sure each alert is taken by
    /// one of them.
    pub fn spawn_scheduler(self) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(SCHEDULE_POLL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut failing = false;
            loop {
                ticker.tick().await;
                // A full batch means more may be due: carry on at once.
                loop {
                    match self.send_due(Utc::now()).await {
                        Ok(taken) => {
                            if failing {
                                tracing::info!("scheduled alerts can be read again");
                                failing = false;
                            }
                            if taken < SEND_BATCH as usize {
                                break;
                            }
                        }
                        Err(e) => {
                            // Once per outage, not once a second.
                            if !failing {
                                tracing::warn!(error = ?e, "cannot read scheduled alerts; trying again every second");
                                failing = true;
                            }
                            break;
                        }
                    }
                }
            }
        })
    }

    /// The alert, its audit trail and what workers actually delivered.
    pub async fn alert_details(
        &self,
        id: AlertId,
        scope: &Scope,
    ) -> Result<AlertDetails, AppError> {
        let alert = self.visible(id, scope).await?;
        let deliveries = self.alerts.list_deliveries(id).await?;
        let live_stats = match self.stats.get(id.0).await {
            Ok(stats) => stats,
            Err(e) => {
                tracing::warn!(alert_id = %id.0, error = ?e, "live delivery stats unavailable");
                None
            }
        };
        Ok(AlertDetails {
            alert,
            deliveries,
            live_stats,
        })
    }

    /// The alerts the operator may see, newest first.
    pub async fn recent(&self, limit: i64, scope: &Scope) -> Result<Vec<AlertRecord>, AppError> {
        self.alerts.recent_alerts(limit, scope).await
    }
}

/// What a change to an alert that no device has yet did: nothing was
/// published.
fn not_published(record: &AlertRecord) -> Result<LifecycleResult, AppError> {
    Ok(LifecycleResult {
        alert_id: record.alert.id.0.to_string(),
        status: record.status,
        revision: record.alert.revision,
        shards_targeted: 0,
        shards_published: 0,
        failed_shards: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Fails for the listed shards and takes `delay` per publish.
    struct FakePublisher {
        fail_for: HashSet<String>,
        delay: Duration,
        seen: Mutex<Vec<String>>,
    }

    impl FakePublisher {
        fn new(fail_for: &[&str], delay_ms: u64) -> Self {
            Self {
                fail_for: fail_for.iter().map(|s| s.to_string()).collect(),
                delay: Duration::from_millis(delay_ms),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl AlertPublisher for FakePublisher {
        fn publish<'a>(
            &'a self,
            subject: &'a str,
            payload: Vec<u8>,
        ) -> BoxFuture<'a, Result<(), AppError>> {
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                assert_eq!(payload, b"payload");
                self.seen.lock().unwrap().push(subject.to_string());
                let shard = subject.strip_prefix("alerts.geo.").unwrap();
                if self.fail_for.contains(shard) {
                    Err(AppError::Messaging(format!("{shard} unreachable")))
                } else {
                    Ok(())
                }
            })
        }
    }

    fn prefixes(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("s{i:03}")).collect()
    }

    #[tokio::test]
    async fn one_failing_shard_does_not_stop_the_others() {
        let publisher = FakePublisher::new(&["s002", "s005"], 1);
        let targets = prefixes(8);
        let outcomes = publish_to_shards(&publisher, &targets, b"payload").await;

        assert_eq!(outcomes.len(), 8);
        let mut failed: Vec<&str> = outcomes
            .iter()
            .filter(|(_, r)| r.is_err())
            .map(|(p, _)| p.as_str())
            .collect();
        failed.sort();
        assert_eq!(failed, ["s002", "s005"]);

        // every shard was attempted exactly once
        let mut seen = publisher.seen.lock().unwrap().clone();
        seen.sort();
        let expected: Vec<String> = targets.iter().map(|p| format!("alerts.geo.{p}")).collect();
        assert_eq!(seen, expected);
    }

    #[tokio::test]
    async fn shards_are_published_in_parallel_not_one_by_one() {
        // 32 shards x 50 ms would take 1.6 s one by one. With 16 in flight it
        // takes about 100 ms.
        let publisher = FakePublisher::new(&[], 50);
        let targets = prefixes(32);
        let started = Instant::now();
        let outcomes = publish_to_shards(&publisher, &targets, b"payload").await;
        let elapsed = started.elapsed();

        assert_eq!(outcomes.len(), 32);
        assert!(outcomes.iter().all(|(_, r)| r.is_ok()));
        assert!(
            elapsed < Duration::from_millis(800),
            "dispatch took {elapsed:?}; shards are not being published concurrently"
        );
    }

    #[tokio::test]
    async fn an_outage_costs_one_timeout_not_one_per_shard() {
        // Everything fails slowly (like an unreachable NATS). The total time
        // must stay near a single delay rather than the sum.
        let all: Vec<String> = prefixes(16);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let publisher = FakePublisher::new(&refs, 100);
        let started = Instant::now();
        let outcomes = publish_to_shards(&publisher, &all, b"payload").await;
        assert!(outcomes.iter().all(|(_, r)| r.is_err()));
        assert!(started.elapsed() < Duration::from_millis(600));
    }

    #[test]
    fn summarize_totals_sorts_and_keeps_the_legacy_field() {
        let shard = |p: &str, in_shard: i64, in_radius: i64| ShardDispatch {
            shard_prefix: p.into(),
            devices_in_shard: in_shard,
            devices_in_radius: in_radius,
        };
        let id = AlertId::new();
        let result = summarize(
            id,
            5,
            vec![
                shard("tkrw", 10, 3),
                shard("tkrt", 20, 7),
                shard("tkrs", 5, 0),
            ],
            vec!["tkrv".into(), "tkrr".into()],
        );

        assert_eq!(result.alert_id, id.0.to_string());
        assert_eq!(result.shards_targeted, 5);
        assert_eq!(result.shards_published, 3);
        assert_eq!(result.devices_in_radius, 10);
        assert_eq!(result.devices_in_targeted_shards, 35);
        assert_eq!(result.total_devices_notified, result.devices_in_radius);
        let order: Vec<&str> = result
            .per_shard
            .iter()
            .map(|s| s.shard_prefix.as_str())
            .collect();
        assert_eq!(order, ["tkrs", "tkrt", "tkrw"]);
        assert_eq!(result.failed_shards, ["tkrr", "tkrv"]);
        assert!(result.is_partial());
    }

    #[test]
    fn a_clean_dispatch_is_not_partial() {
        let result = summarize(AlertId::new(), 0, vec![], vec![]);
        assert!(!result.is_partial());
        assert_eq!(result.devices_in_radius, 0);
    }
}
