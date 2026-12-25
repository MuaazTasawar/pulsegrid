use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_nats::jetstream::consumer::{pull, AckPolicy, DeliverPolicy};
use async_nats::jetstream::stream::{Config as StreamConfig, DiscardPolicy, StorageType};
use bytes::Bytes;
use chrono::{DateTime, SubsecRound, Utc};
use domain::protocol::{
    alert_subject, control_subject, ALERT_STREAM_NAME, ALERT_SUBJECT_WILDCARD,
    TELEMETRY_DELIVERY_SUBJECT,
};
use domain::{AlertEvent, AppError, DeliveryTelemetry, ServerMessage};
use futures_util::StreamExt;
use uuid::Uuid;

pub use async_nats::jetstream;
pub use async_nats::Client;

/// How long a single publish attempt (including the flush) is allowed
/// to take before we give up and treat it as a failure. Without this,
/// a genuine NATS outage causes publish() to hang on the client's own
/// internal reconnect/retry logic indefinitely -- unacceptable for a
/// time-critical alert system, where a fast, visible failure is far
/// better than a silent hang. Discovered via manual outage testing
/// (stopping the NATS container mid-request) rather than assumed.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(3);

/// How many stored messages a replay asks the server for at a time.
const REPLAY_BATCH: usize = 500;

/// How often the stream keeper looks whether the connection was made anew.
const STREAM_KEEPER_INTERVAL: Duration = Duration::from_secs(1);

/// How long a replay waits for one batch of the stored messages it knows are
/// there. They normally arrive within milliseconds.
const REPLAY_FETCH_WAIT: Duration = Duration::from_secs(2);

/// A replay reads the stream this far before the cursor. The cursor is an
/// alert's `created_at` (the publisher's clock) while the stream orders
/// messages by the NATS server's clock; the two machines can disagree, and
/// without this margin an alert could be skipped. The exact cut is made
/// afterwards on the alerts' own `created_at`.
const REPLAY_CLOCK_SKEW_TOLERANCE_SECS: i64 = 60;

fn msg_err<E: std::fmt::Display>(e: E) -> AppError {
    AppError::Messaging(e.to_string())
}

/// The most JetStream replicas a stream can have.
pub const MAX_STREAM_REPLICAS: usize = 5;

/// The servers in `NATS_URL`: one URL, or several separated by commas
/// (members of one cluster). The client connects to one of them and moves
/// to another when it is lost.
pub fn server_addrs(nats_url: &str) -> Result<Vec<async_nats::ServerAddr>, AppError> {
    let addrs: Result<Vec<_>, _> = nats_url
        .split(',')
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(|u| {
            u.parse::<async_nats::ServerAddr>().map_err(|e| {
                AppError::Config(format!("NATS_URL: a server address is not valid: {e}"))
            })
        })
        .collect();
    let addrs = addrs?;
    if addrs.is_empty() {
        return Err(AppError::Config("NATS_URL names no server".into()));
    }
    Ok(addrs)
}

pub async fn connect(nats_url: &str) -> Result<Client, AppError> {
    async_nats::connect(server_addrs(nats_url)?)
        .await
        .map_err(msg_err)
}

/// True while the client currently has a live connection to the server.
pub fn is_connected(client: &Client) -> bool {
    matches!(
        client.connection_state(),
        async_nats::connection::State::Connected
    )
}

/// How many times the client connected so far: once at the start, and again
/// each time it had lost the connection.
pub fn connection_count(client: &Client) -> u64 {
    client.statistics().connects.load(Ordering::Relaxed)
}

/// Publishes raw bytes to a subject, bounded by PUBLISH_TIMEOUT. If the
/// timeout elapses (e.g. NATS is unreachable), returns an error rather
/// than hanging -- the caller (alert_dispatch_service) already treats
/// any Err here as a failed shard and continues to the next one, so
/// this timeout is what actually makes that partial-failure handling
/// meaningful under a real outage instead of just correct on paper.
pub async fn publish(client: &Client, subject: &str, payload: Vec<u8>) -> Result<(), AppError> {
    let publish_and_flush = async {
        client
            .publish(subject.to_string(), payload.into())
            .await
            .map_err(msg_err)?;
        client.flush().await.map_err(msg_err)?;
        Ok::<(), AppError>(())
    };

    tokio::time::timeout(PUBLISH_TIMEOUT, publish_and_flush)
        .await
        .map_err(|_| {
            AppError::Messaging(format!(
                "publish to subject '{subject}' timed out after {}s (NATS may be unreachable)",
                PUBLISH_TIMEOUT.as_secs()
            ))
        })?
}

pub async fn subscribe_and_handle<F>(
    client: &Client,
    subject: &str,
    mut handler: F,
) -> Result<(), AppError>
where
    F: FnMut(Vec<u8>) + Send,
{
    let mut sub = client
        .subscribe(subject.to_string())
        .await
        .map_err(msg_err)?;

    while let Some(message) = sub.next().await {
        handler(message.payload.to_vec());
    }
    Ok(())
}

// ---------------------------------------------------------------------
// JetStream: durable alerts and replay
// ---------------------------------------------------------------------

/// Creates (or updates) the `ALERTS` stream that durably stores every
/// published alert for `max_age`, kept on `replicas` servers of the NATS
/// cluster (1 for a single server; 3 survives the loss of one server).
/// Safe to call from every process at startup, as long as every process is
/// given the same values: the last one to start wins. Publishing to `alerts.geo.<prefix>` through JetStream still
/// reaches plain core subscribers, so live fanout latency is unchanged.
pub async fn ensure_alert_stream(
    client: &Client,
    max_age: Duration,
    replicas: usize,
) -> Result<(), AppError> {
    let js = jetstream::new(client.clone());
    js.create_or_update_stream(StreamConfig {
        name: ALERT_STREAM_NAME.to_string(),
        subjects: vec![ALERT_SUBJECT_WILDCARD.to_string()],
        max_age,
        storage: StorageType::File,
        discard: DiscardPolicy::Old,
        num_replicas: replicas,
        ..Default::default()
    })
    .await
    .map_err(|e| {
        AppError::Messaging(format!(
            "could not create the alert stream with {replicas} replica(s) (is JetStream enabled, \
             and does the cluster have that many servers?): {e}"
        ))
    })?;
    Ok(())
}

/// Makes sure the alert stream exists again each time the connection to NATS
/// was lost and is back. A server that lost its disk comes back without the
/// stream, and every durable publish would fail until a service restarted.
pub fn spawn_stream_keeper(
    client: Client,
    max_age: Duration,
    replicas: usize,
) -> tokio::task::JoinHandle<()> {
    let mut checked = connection_count(&client);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(STREAM_KEEPER_INTERVAL).await;
            let now = connection_count(&client);
            if now == checked || !is_connected(&client) {
                continue;
            }
            match ensure_alert_stream(&client, max_age, replicas).await {
                Ok(()) => {
                    checked = now;
                    tracing::info!("nats connected again, alert stream ready");
                }
                Err(e) => tracing::warn!(error = %e, "the alert stream is not ready; retrying"),
            }
        }
    })
}

/// Publishes an alert payload to JetStream and waits for the server's
/// acknowledgement that it was persisted, bounded by the same timeout as
/// plain publishes. Returns the stream sequence number.
pub async fn publish_durable(
    client: &Client,
    subject: &str,
    payload: Vec<u8>,
) -> Result<u64, AppError> {
    let js = jetstream::new(client.clone());
    let publish = async {
        let ack = js
            .publish(subject.to_string(), Bytes::from(payload))
            .await
            .map_err(msg_err)?;
        let ack = ack.await.map_err(msg_err)?;
        Ok::<u64, AppError>(ack.sequence)
    };
    tokio::time::timeout(PUBLISH_TIMEOUT, publish)
        .await
        .map_err(|_| {
            AppError::Messaging(format!(
                "durable publish to '{subject}' timed out after {}s (NATS may be unreachable)",
                PUBLISH_TIMEOUT.as_secs()
            ))
        })?
}

/// Returns what was stored for one shard strictly after `since` (oldest
/// first; of more than `max`, the newest `max`): alerts, updates of alerts,
/// and cancellations.
/// `since` is compared with each event's own time (an alert's `created_at`
/// or `updated_at`), so it is exact even when the publisher and the NATS server
/// disagree about the time by up to a minute (see
/// `REPLAY_CLOCK_SKEW_TOLERANCE_SECS`). Uses a short-lived ephemeral consumer
/// that is deleted again afterwards. The caller still filters by the
/// device's location.
///
/// Reading fewer messages than the consumer was created with is an error,
/// not a short result: in a cluster the consumer lives on one of the
/// servers, and if that one is lost the messages simply stop coming. The
/// caller can try again, which makes a new consumer.
pub async fn replay_alerts(
    client: &Client,
    shard_prefix: &str,
    since: DateTime<Utc>,
    max: usize,
) -> Result<Vec<AlertEvent>, AppError> {
    replay_alerts_where(client, shard_prefix, since, max, |_| true).await
}

/// `replay_alerts`, of only the events that `keep` accepts. The others do
/// not count towards `max`: however many alerts one organisation sends, they
/// push none of another's out of the answer.
pub async fn replay_alerts_where(
    client: &Client,
    shard_prefix: &str,
    since: DateTime<Utc>,
    max: usize,
    keep: impl Fn(&AlertEvent) -> bool,
) -> Result<Vec<AlertEvent>, AppError> {
    let max = max.max(1);
    let js = jetstream::new(client.clone());
    let stream = js.get_stream(ALERT_STREAM_NAME).await.map_err(msg_err)?;

    let server_start = since - chrono::Duration::seconds(REPLAY_CLOCK_SKEW_TOLERANCE_SECS);
    let start_nanos = server_start.timestamp_nanos_opt().unwrap_or(0).max(0) as i128;
    let start_time =
        time::OffsetDateTime::from_unix_timestamp_nanos(start_nanos).map_err(msg_err)?;

    let consumer = stream
        .create_consumer(pull::Config {
            filter_subject: alert_subject(shard_prefix),
            deliver_policy: DeliverPolicy::ByStartTime { start_time },
            ack_policy: AckPolicy::None,
            inactive_threshold: Duration::from_secs(10),
            memory_storage: true,
            ..Default::default()
        })
        .await
        .map_err(msg_err)?;
    let consumer_name = consumer.cached_info().name.clone();
    let expected = usize::try_from(consumer.cached_info().num_pending).unwrap_or(usize::MAX);

    // Everything is read, however much it is: the minute before the cursor
    // comes first, and what was missed is at the end.
    let mut events = VecDeque::new();
    let mut received = 0usize;
    while received < expected {
        let before = received;
        let mut batch = consumer
            .fetch()
            .max_messages(REPLAY_BATCH.min(expected - received))
            .expires(REPLAY_FETCH_WAIT)
            .messages()
            .await
            .map_err(msg_err)?;
        while let Some(message) = batch.next().await {
            let message = message.map_err(msg_err)?;
            received += 1;
            match AlertEvent::parse(&message.payload) {
                Ok(event)
                    if event.at().trunc_subsecs(6) > since.trunc_subsecs(6) && keep(&event) =>
                {
                    if events.len() == max {
                        events.pop_front();
                    }
                    events.push_back(event)
                }
                Ok(_) => {} // from before the cursor (already seen), or not wanted
                Err(e) => tracing::warn!(error = %e, "skipping unparseable stored alert"),
            }
        }
        if received == before {
            break;
        }
    }

    // Best effort, and without waiting for it: the consumer would also
    // expire by itself, and the device is waiting for its alerts.
    tokio::spawn(async move {
        let _ = stream.delete_consumer(&consumer_name).await;
    });
    if received < expected {
        return Err(AppError::Messaging(format!(
            "only {received} of {expected} stored alerts of shard {shard_prefix} could be read"
        )));
    }
    Ok(events.into())
}

// ---------------------------------------------------------------------
// Control and telemetry messages
// ---------------------------------------------------------------------

/// Tells whichever worker holds `device_id`'s socket to forward `message`
/// to the device (for example "your shard changed" or "you were revoked").
pub async fn publish_control(
    client: &Client,
    device_id: Uuid,
    message: &ServerMessage,
) -> Result<(), AppError> {
    publish(
        client,
        &control_subject(device_id),
        message.to_json().into_bytes(),
    )
    .await
}

/// Fire-and-forget delivery telemetry for the live dashboard. Failures are
/// returned but callers normally just log them.
pub async fn publish_telemetry(
    client: &Client,
    telemetry: &DeliveryTelemetry,
) -> Result<(), AppError> {
    let payload = serde_json::to_vec(telemetry).map_err(msg_err)?;
    client
        .publish(TELEMETRY_DELIVERY_SUBJECT.to_string(), payload.into())
        .await
        .map_err(msg_err)
}

#[cfg(test)]
mod server_list_tests {
    use super::*;

    #[test]
    fn one_or_several_servers() {
        assert_eq!(server_addrs("nats://localhost:4222").unwrap().len(), 1);
        let three = server_addrs("nats://n1:4222, nats://n2:4222,nats://n3:4222,").unwrap();
        let hosts: Vec<_> = three.iter().map(|a| a.host().to_string()).collect();
        assert_eq!(hosts, ["n1", "n2", "n3"]);
        assert!(server_addrs("").is_err());
        assert!(server_addrs(" , ").is_err());
        assert!(server_addrs("nats://n1:4222,http://n2:80").is_err());
    }
}
