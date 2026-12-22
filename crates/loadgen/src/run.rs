//! One load generator's part of a run, in two steps:
//!
//! 1. [`prepare`]: register the devices, connect each to the worker the
//!    coordinator names, and wait until every device has finished its
//!    connect-time replay, so old alerts do not pollute the run.
//! 2. [`Prepared::fire`]: send the warm-up and measured alerts, keep
//!    listening for `drain_secs`, delete the devices and report.
//!
//! With `--reconnect` the devices reconnect when their connection is lost,
//! for runs in which something fails on purpose: the report then also says
//! how long that took and which alerts were refused (see `device.rs`).
//!
//! A single-machine run does both at once. Several machines prepare first,
//! and the conductor tells them all to fire together.
//!
//! Latency: the clock starts immediately BEFORE `POST /alerts` is sent and
//! stops when the binary frame is decoded on the device's socket, on this
//! machine's monotonic clock. So it covers the HTTP call, database work, the
//! NATS publish and the worker's fan-out, but not real mobile networks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use futures_util::{stream, StreamExt};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::Error as WsError;
use uuid::Uuid;

use crate::device::{Arrival, Device, Listener, Recovery};
use crate::report::{new_hist, Hist, MachineReport, RecoveryReport};

/// What to do in a run. The same for every machine of a multi-machine run.
#[derive(clap::Args, Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Spec {
    /// Devices to register and keep connected (per machine).
    #[arg(long, default_value_t = 200)]
    pub devices: usize,
    /// Measured alerts to send (per machine).
    #[arg(long, default_value_t = 20)]
    pub alerts: usize,
    /// Alerts sent first and excluded from the statistics.
    #[arg(long, default_value_t = 2)]
    pub warmup_alerts: usize,
    /// Pause between alerts (per machine).
    #[arg(long, default_value_t = 500)]
    pub interval_ms: u64,
    /// Latitude of the centre point.
    #[arg(long, default_value_t = 24.8607, allow_negative_numbers = true)]
    pub lat: f64,
    /// Longitude of the centre point.
    #[arg(long, default_value_t = 67.0011, allow_negative_numbers = true)]
    pub lon: f64,
    /// Devices are scattered uniformly inside this radius around the centre.
    #[arg(long, default_value_t = 3000.0)]
    pub spread_meters: f64,
    /// Alert radius. Must comfortably exceed the spread so every device is inside.
    #[arg(long, default_value_t = 5000.0)]
    pub radius_meters: f64,
    /// How many devices are set up at the same time.
    #[arg(long, default_value_t = 64)]
    pub setup_concurrency: usize,
    /// How long to keep listening after the last alert.
    #[arg(long, default_value_t = 5)]
    pub drain_secs: u64,
    /// Longest wait for all devices to finish their connect-time replay.
    #[arg(long, default_value_t = 60)]
    pub replay_wait_secs: u64,
    /// Do not delete the devices afterwards.
    #[arg(long)]
    pub keep_devices: bool,
    /// Reconnect a device that loses its connection, as a real one would,
    /// and report how long it took. For runs in which a service or a
    /// dependency fails on purpose.
    #[arg(long)]
    #[serde(default)]
    pub reconnect: bool,
    /// Connections dropped on purpose each second (per machine) while the
    /// alerts are sent, so that some device is always reconnecting. Needs
    /// --reconnect.
    #[arg(long, default_value_t = 0.0)]
    #[serde(default)]
    pub drop_per_sec: f64,
}

impl Spec {
    /// Refuses settings that would give meaningless numbers.
    pub fn check(&self) -> Result<()> {
        if self.devices == 0 || self.alerts == 0 {
            bail!("--devices and --alerts must be at least 1");
        }
        if !(self.lat.is_finite() && self.lon.is_finite())
            || !(-90.0..=90.0).contains(&self.lat)
            || !(-180.0..=180.0).contains(&self.lon)
        {
            bail!("--lat and --lon must be a valid position");
        }
        if !(self.spread_meters >= 0.0 && self.spread_meters <= self.radius_meters * 0.9) {
            bail!(
                "--spread-meters ({}) must be at most 90% of --radius-meters ({}), \
                 otherwise some devices are outside the alert circle and the expected \
                 delivery count is wrong",
                self.spread_meters,
                self.radius_meters
            );
        }
        if !(0.0..=1000.0).contains(&self.drop_per_sec) {
            bail!("--drop-per-sec must be between 0 and 1000");
        }
        if self.drop_per_sec > 0.0 && !self.reconnect {
            bail!("--drop-per-sec needs --reconnect: the dropped devices would never come back");
        }
        Ok(())
    }
}

/// Where the coordinator is and the key to send alerts with. Kept apart from
/// [`Spec`], so a conductor can never point an agent somewhere else.
#[derive(Debug, Clone)]
pub struct Target {
    pub coordinator: String,
    pub operator_key: String,
    /// Sent as `X-Enrolment-Key` when registering devices.
    pub enrolment_key: Option<String>,
}

struct Connected {
    token: String,
    ws_url: String,
    task: JoinHandle<()>,
    drops: mpsc::Sender<()>,
}

/// Devices connected and done with their replay, ready to fire.
pub struct Prepared {
    spec: Spec,
    target: Target,
    http: reqwest::Client,
    name: String,
    connected: Vec<Connected>,
    arrivals: mpsc::UnboundedReceiver<Arrival>,
    recovery: Option<Arc<Recovery>>,
    report: MachineReport,
}

impl Prepared {
    pub fn devices_connected(&self) -> usize {
        self.connected.len()
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        for c in &self.connected {
            c.task.abort();
        }
    }
}

/// A random point inside a circle of `spread_m` metres around (lat, lon).
fn scatter(rng: &mut impl Rng, lat: f64, lon: f64, spread_m: f64) -> (f64, f64) {
    let r = spread_m * rng.gen::<f64>().sqrt();
    let theta = rng.gen::<f64>() * std::f64::consts::TAU;
    let dlat = r * theta.cos() / 111_320.0;
    let dlon = r * theta.sin() / (111_320.0 * lat.to_radians().cos());
    (lat + dlat, lon + dlon)
}

pub fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("building the HTTP client")
}

/// How many times one setup step is tried in all, and the pause before the
/// first retry (doubled before each later one).
const SETUP_ATTEMPTS: u32 = 4;
const SETUP_RETRY_PAUSE: Duration = Duration::from_millis(250);

/// A refusal the API documents as temporary, such as no worker holding the
/// device's shard yet.
#[derive(Debug)]
pub(crate) struct TryAgain(pub(crate) &'static str);

impl std::fmt::Display for TryAgain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for TryAgain {}

fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

/// Whether a real device would try the step again after a pause: the service
/// said so (429, 502, 503, 504, or no worker for the shard yet), or the
/// connection was refused or dropped before the step happened. A timeout is
/// not retried: the step may have happened, and registering again would leave
/// a device behind.
fn is_retryable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if cause.downcast_ref::<TryAgain>().is_some() {
            return true;
        }
        if let Some(e) = cause.downcast_ref::<reqwest::Error>() {
            return e.status().is_some_and(|s| retryable_status(s.as_u16())) || e.is_connect();
        }
        if let Some(e) = cause.downcast_ref::<WsError>() {
            return match e {
                WsError::Http(response) => retryable_status(response.status().as_u16()),
                WsError::Io(_)
                | WsError::Protocol(ProtocolError::HandshakeIncomplete)
                | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
                _ => false,
            };
        }
        false
    })
}

/// Runs one setup step, trying it again (up to [`SETUP_ATTEMPTS`] in all) when
/// it fails in a way a real device would retry. Each retry is counted.
async fn with_retries<T, F, Fut>(retries: &AtomicUsize, mut step: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut pause = SETUP_RETRY_PAUSE;
    let mut attempt = 1;
    loop {
        match step().await {
            Ok(value) => return Ok(value),
            Err(e) if attempt < SETUP_ATTEMPTS && is_retryable(&e) => {
                retries.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(pause).await;
                pause *= 2;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// How a device reaches the coordinator.
#[derive(Clone)]
struct Api {
    http: reqwest::Client,
    base: String,
    /// Sent as `X-Enrolment-Key` when registering.
    enrolment_key: Option<Arc<str>>,
}

/// Where a device reports what happens on its connection.
#[derive(Clone)]
struct Signals {
    arrivals: mpsc::UnboundedSender<Arrival>,
    ready: mpsc::UnboundedSender<()>,
    recovery: Option<Arc<Recovery>>,
}

/// Registers one device, gets a ticket, connects to the worker the
/// coordinator names, and starts a task that reads frames until the socket
/// ends (and, with `--reconnect`, from the next one). Registration, and the ticket with the connection (a ticket works
/// once), are each retried like a real device would.
async fn connect_device(
    api: Api,
    idx: usize,
    point: (f64, f64),
    signals: Signals,
    retries: Arc<AtomicUsize>,
) -> Result<Connected> {
    let Api {
        http,
        base,
        enrolment_key,
    } = api;
    let registered: Value = with_retries(&retries, || async {
        let mut request = http
            .post(format!("{base}/devices/register"))
            .json(&json!({ "lat": point.0, "lon": point.1 }));
        if let Some(key) = &enrolment_key {
            request = request.header("X-Enrolment-Key", key.as_ref());
        }
        request
            .send()
            .await
            .context("POST /devices/register")?
            .error_for_status()
            .context("register was refused")?
            .json::<Value>()
            .await
            .context("register response")
    })
    .await?;
    let device_id: Uuid = registered["device_id"]
        .as_str()
        .context("register response has no device_id")?
        .parse()
        .context("device_id is not a uuid")?;
    let token = registered["token"]
        .as_str()
        .context("register response has no token")?
        .to_owned();

    let device = Device {
        http,
        base,
        idx,
        id: device_id,
        token: token.clone(),
    };
    let (ws_url, socket) = with_retries(&retries, || device.connect()).await?;

    let (drops, drop_rx) = mpsc::channel(1);
    let listener = Listener {
        device,
        arrivals: signals.arrivals,
        ready: Some(signals.ready),
        drops: drop_rx,
        recovery: signals.recovery,
    };
    Ok(Connected {
        token,
        ws_url,
        task: tokio::spawn(listener.run(socket)),
        drops,
    })
}

fn keep_example(errors: &mut Vec<String>, message: String) {
    if errors.len() < 3 && !errors.contains(&message) {
        errors.push(message);
    }
}

/// Step 1: registers and connects `spec.devices` devices and waits for their
/// replay. `name` labels this machine in the report.
pub async fn prepare(spec: Spec, target: Target, name: String) -> Result<Prepared> {
    spec.check()?;
    let http = http_client()?;
    let base = target.coordinator.trim_end_matches('/').to_owned();
    let points: Vec<(f64, f64)> = {
        let mut rng = rand::thread_rng();
        (0..spec.devices)
            .map(|_| scatter(&mut rng, spec.lat, spec.lon, spec.spread_meters))
            .collect()
    };
    let (arrival_tx, arrival_rx) = mpsc::unbounded_channel::<Arrival>();
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel::<()>();
    let recovery = spec.reconnect.then(Recovery::new);
    let signals = Signals {
        arrivals: arrival_tx,
        ready: ready_tx,
        recovery: recovery.clone(),
    };
    let retries = Arc::new(AtomicUsize::new(0));
    let api = Api {
        http: http.clone(),
        base: base.clone(),
        enrolment_key: target.enrolment_key.as_deref().map(Arc::from),
    };

    eprintln!(
        "-> registering and connecting {} devices ({} at a time)",
        spec.devices, spec.setup_concurrency
    );
    let results: Vec<Result<Connected>> = stream::iter(points.into_iter().enumerate())
        .map(|(idx, point)| {
            connect_device(api.clone(), idx, point, signals.clone(), retries.clone())
        })
        .buffer_unordered(spec.setup_concurrency.max(1))
        .collect()
        .await;
    drop(signals);

    let mut report = MachineReport {
        name: name.clone(),
        devices_requested: spec.devices,
        ..Default::default()
    };
    let mut connected: Vec<Connected> = Vec::new();
    for result in results {
        match result {
            Ok(c) => connected.push(c),
            Err(e) => {
                report.devices_failed += 1;
                keep_example(&mut report.errors, format!("{e:#}"));
            }
        }
    }
    report.devices_connected = connected.len();
    report.setup_retries = retries.load(Ordering::Relaxed);
    eprintln!(
        "   connected {}, failed {}, {} setup step(s) retried",
        connected.len(),
        report.devices_failed,
        report.setup_retries
    );
    for message in &report.errors {
        eprintln!("   e.g. {message}");
    }
    if connected.is_empty() {
        bail!("no device could connect; is RATE_LIMIT_DISABLED=true set, and is a worker running?");
    }
    for c in &connected {
        *report
            .devices_per_worker
            .entry(c.ws_url.clone())
            .or_default() += 1;
    }
    for (url, count) in &report.devices_per_worker {
        eprintln!("   {url}: {count} devices");
    }

    eprintln!("-> waiting for the connect-time replay to finish on every device");
    let deadline = tokio::time::sleep(Duration::from_secs(spec.replay_wait_secs));
    tokio::pin!(deadline);
    let mut replay_done = 0usize;
    while replay_done < connected.len() {
        tokio::select! {
            signal = ready_rx.recv() => {
                if signal.is_none() {
                    break;
                }
                replay_done += 1;
            }
            _ = &mut deadline => break,
        }
    }
    eprintln!(
        "   {replay_done}/{} devices finished the replay",
        connected.len()
    );

    Ok(Prepared {
        spec,
        target: Target {
            coordinator: base,
            operator_key: target.operator_key,
            enrolment_key: target.enrolment_key,
        },
        http,
        name,
        connected,
        arrivals: arrival_rx,
        recovery,
        report,
    })
}

struct Posted {
    alert_id: Uuid,
    t0: Instant,
    took: Duration,
}

/// For how long alerts could not be sent: from the request that was refused
/// first to the next one that was accepted.
#[derive(Default)]
struct SendOutage {
    since: Option<Instant>,
    longest: Duration,
}

impl SendOutage {
    fn refused(&mut self, at: Instant) {
        self.since.get_or_insert(at);
    }

    fn accepted(&mut self, at: Instant) {
        if let Some(since) = self.since.take() {
            self.longest = self.longest.max(at.saturating_duration_since(since));
        }
    }

    fn is_down(&self) -> bool {
        self.since.is_some()
    }

    /// The longest one; one that has not ended counts up to `now`.
    fn longest(&self, now: Instant) -> Duration {
        let open = self.since.map(|s| now.saturating_duration_since(s));
        self.longest.max(open.unwrap_or_default())
    }
}

async fn post_alert(http: &reqwest::Client, base: &str, key: &str, body: &Value) -> Result<Posted> {
    let t0 = Instant::now();
    let response = http
        .post(format!("{base}/alerts"))
        .header("X-API-Key", key)
        .json(body)
        .send()
        .await
        .context("POST /alerts")?;
    let took = t0.elapsed();
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        bail!("POST /alerts returned {status}: {text}");
    }
    let value: Value = response.json().await.context("alert response")?;
    // 207: it was saved, but not every shard got it. An operator would send
    // it again, so it is not one of the alerts every device must receive.
    if status.as_u16() == 207 {
        bail!(
            "POST /alerts returned 207: not published to shards {}",
            value["failed_shards"]
        );
    }
    let alert_id = value["alert_id"]
        .as_str()
        .context("alert response has no alert_id")?
        .parse()
        .context("alert_id is not a uuid")?;
    Ok(Posted { alert_id, t0, took })
}

impl Prepared {
    /// Step 2: sends the alerts, listens, cleans up and reports.
    pub async fn fire(mut self) -> Result<MachineReport> {
        let spec = self.spec.clone();
        let base = self.target.coordinator.clone();
        let total = spec.warmup_alerts + spec.alerts;
        eprintln!(
            "-> sending {} warm-up + {} measured alerts, one every {} ms",
            spec.warmup_alerts, spec.alerts, spec.interval_ms
        );
        // Alerts sent before this are replays of earlier runs.
        let started = Instant::now();
        let mut sent: HashMap<Uuid, (Instant, bool)> = HashMap::new();
        let mut report = std::mem::take(&mut self.report);
        let mut post_hist = new_hist();
        let mut ticker = tokio::time::interval(Duration::from_millis(spec.interval_ms.max(1)));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let dropper = self.start_dropping();
        let mut sending = SendOutage::default();
        for n in 0..total {
            ticker.tick().await;
            let measured = n >= spec.warmup_alerts;
            let body = json!({
                "lat": spec.lat,
                "lon": spec.lon,
                "radius_meters": spec.radius_meters,
                "severity": "warning",
                "title": format!("loadgen {} {}", self.name, n + 1),
                "message": "load generator",
            });
            let asked = Instant::now();
            match post_alert(&self.http, &base, &self.target.operator_key, &body).await {
                Ok(posted) => {
                    sending.accepted(posted.t0 + posted.took);
                    if measured {
                        post_hist.saturating_record(posted.took.as_micros() as u64);
                        report.measured_alerts.push(posted.alert_id);
                    }
                    sent.insert(posted.alert_id, (posted.t0, measured));
                }
                Err(e) => {
                    sending.refused(asked);
                    report.alerts_failed += 1;
                    keep_example(&mut report.errors, format!("{e:#}"));
                }
            }
            if (n + 1).is_multiple_of(10) || n + 1 == total {
                eprintln!("   {}/{} alerts sent", n + 1, total);
            }
        }

        if let Some(dropper) = dropper {
            dropper.abort();
        }
        let sending_ended = Instant::now();

        eprintln!("-> listening for {} more seconds", spec.drain_secs);
        tokio::time::sleep(Duration::from_secs(spec.drain_secs)).await;

        // Read before the tasks stop: a device still down now did not recover.
        report.recovery = self.recovery.as_ref().map(|recovery| RecoveryReport {
            send_outage_secs: sending.longest(sending_ended).as_secs_f64(),
            sending_down_at_end: sending.is_down(),
            ..recovery.report()
        });
        for c in &self.connected {
            c.task.abort();
        }
        self.arrivals.close();
        let mut arrivals: Vec<Arrival> = Vec::new();
        while let Some(arrival) = self.arrivals.recv().await {
            arrivals.push(arrival);
        }

        if !spec.keep_devices {
            self.delete_devices().await;
        }

        let mut latency = new_hist();
        let mut seen: HashSet<(Uuid, usize)> = HashSet::new();
        let mut last_arrival: Option<Instant> = None;
        let first_t0 = sent.values().filter(|(_, m)| *m).map(|(t, _)| *t).min();
        for arrival in &arrivals {
            if arrival.at < started {
                continue; // a replayed older alert
            }
            if !seen.insert((arrival.alert_id, arrival.device)) {
                report.duplicate_deliveries += 1;
                continue;
            }
            *report.devices_reached.entry(arrival.alert_id).or_default() += 1;
            last_arrival = Some(last_arrival.map_or(arrival.at, |l| l.max(arrival.at)));
            // Latency only for this machine's own measured alerts.
            if let Some((t0, true)) = sent.get(&arrival.alert_id) {
                latency.saturating_record(arrival.at.saturating_duration_since(*t0).as_micros() as u64);
            }
        }
        report.window_secs = match (first_t0, last_arrival) {
            (Some(first), Some(last)) => last.saturating_duration_since(first).as_secs_f64(),
            _ => 0.0,
        };
        report.delivery_latency = Hist(latency);
        report.post_latency = Hist(post_hist);
        Ok(report)
    }

    /// Drops `drop_per_sec` connections a second, picked at random.
    fn start_dropping(&self) -> Option<JoinHandle<()>> {
        if self.spec.drop_per_sec <= 0.0 {
            return None;
        }
        let drops: Vec<mpsc::Sender<()>> = self.connected.iter().map(|c| c.drops.clone()).collect();
        let every = Duration::from_secs_f64(1.0 / self.spec.drop_per_sec);
        Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            loop {
                ticker.tick().await;
                let picked = rand::thread_rng().gen_range(0..drops.len());
                // Full when the device is reconnecting and has one waiting.
                let _ = drops[picked].try_send(());
            }
        }))
    }

    /// Deletes this run's devices.
    pub async fn delete_devices(&mut self) {
        let base = self.target.coordinator.clone();
        let tokens: Vec<String> = self.connected.iter().map(|c| c.token.clone()).collect();
        let total = tokens.len();
        let http = self.http.clone();
        eprintln!("-> deleting the devices");
        let deleted: Vec<bool> = stream::iter(tokens)
            .map(|token| {
                let http = http.clone();
                let url = format!("{base}/devices/me");
                async move {
                    http.delete(url)
                        .bearer_auth(&token)
                        .send()
                        .await
                        .map(|r| r.status().is_success())
                        .unwrap_or(false)
                }
            })
            .buffer_unordered(self.spec.setup_concurrency.max(1))
            .collect()
            .await;
        let ok = deleted.iter().filter(|d| **d).count();
        eprintln!("   deleted {ok}/{total}");
    }
}

/// Number of devices per worker, for messages.
pub fn describe_workers(per_worker: &BTreeMap<String, usize>) -> String {
    per_worker
        .iter()
        .map(|(url, n)| format!("{url}: {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            devices: 10,
            alerts: 5,
            warmup_alerts: 1,
            interval_ms: 100,
            lat: 24.86,
            lon: 67.0,
            spread_meters: 1000.0,
            radius_meters: 2000.0,
            setup_concurrency: 4,
            drain_secs: 1,
            replay_wait_secs: 5,
            keep_devices: false,
            reconnect: false,
            drop_per_sec: 0.0,
        }
    }

    #[test]
    fn dropping_connections_needs_reconnecting_devices() {
        let dropping = Spec {
            drop_per_sec: 2.0,
            ..spec()
        };
        assert!(dropping.check().is_err());
        let reconnecting = Spec {
            reconnect: true,
            ..dropping
        };
        reconnecting.check().expect("valid");
        for drop_per_sec in [-1.0, f64::NAN, f64::INFINITY] {
            let bad = Spec {
                drop_per_sec,
                ..reconnecting.clone()
            };
            assert!(bad.check().is_err(), "{drop_per_sec}");
        }
    }

    #[test]
    fn a_send_outage_lasts_until_the_next_accepted_alert() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut outage = SendOutage::default();
        outage.accepted(at(1));
        assert_eq!(outage.longest(at(9)), Duration::ZERO);
        for s in [2, 5, 8] {
            outage.refused(at(s));
        }
        assert!(outage.is_down());
        assert_eq!(outage.longest(at(9)), Duration::from_secs(7));
        outage.accepted(at(10));
        outage.refused(at(20));
        outage.accepted(at(21));
        assert!(!outage.is_down());
        assert_eq!(outage.longest(at(99)), Duration::from_secs(8));
    }

    fn ws_http(status: u16) -> anyhow::Error {
        let response = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(status)
            .body(None)
            .expect("response");
        anyhow::Error::new(WsError::Http(Box::new(response))).context("websocket connect")
    }

    #[test]
    fn only_temporary_refusals_are_retried() {
        for status in [429, 502, 503, 504] {
            assert!(is_retryable(&ws_http(status)), "{status} is temporary");
        }
        for status in [400, 401, 403, 404, 409] {
            assert!(!is_retryable(&ws_http(status)), "{status} is final");
        }
        let dropped = anyhow::Error::new(WsError::Io(std::io::Error::from(
            std::io::ErrorKind::ConnectionReset,
        )));
        assert!(is_retryable(&dropped));
        let half_done = anyhow::Error::new(WsError::Protocol(ProtocolError::HandshakeIncomplete));
        assert!(is_retryable(&half_done));
        assert!(is_retryable(
            &anyhow::Error::new(TryAgain("no worker yet")).context("ws-ticket")
        ));
        assert!(!is_retryable(&anyhow::anyhow!(
            "register response has no token"
        )));
    }

    #[tokio::test]
    async fn a_step_is_tried_again_until_it_works_or_runs_out_of_attempts() {
        let retries = AtomicUsize::new(0);
        let calls = AtomicUsize::new(0);
        let value = with_retries(&retries, || async {
            if calls.fetch_add(1, Ordering::Relaxed) < 2 {
                Err(anyhow::Error::new(TryAgain("busy")))
            } else {
                Ok(7)
            }
        })
        .await
        .expect("third try works");
        assert_eq!(value, 7);
        assert_eq!(retries.load(Ordering::Relaxed), 2);

        let retries = AtomicUsize::new(0);
        let calls = AtomicUsize::new(0);
        let result: Result<()> = with_retries(&retries, || async {
            calls.fetch_add(1, Ordering::Relaxed);
            Err(anyhow::Error::new(TryAgain("busy")))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), SETUP_ATTEMPTS as usize);
        assert_eq!(retries.load(Ordering::Relaxed), SETUP_ATTEMPTS as usize - 1);

        // A final refusal is not tried again.
        let retries = AtomicUsize::new(0);
        let calls = AtomicUsize::new(0);
        let result: Result<()> = with_retries(&retries, || async {
            calls.fetch_add(1, Ordering::Relaxed);
            Err(ws_http(401))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(retries.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn specs_that_give_meaningless_numbers_are_refused() {
        assert!(spec().check().is_ok());
        for broken in [
            Spec {
                devices: 0,
                ..spec()
            },
            Spec {
                alerts: 0,
                ..spec()
            },
            Spec {
                spread_meters: 1900.0,
                ..spec()
            },
            Spec {
                spread_meters: f64::NAN,
                ..spec()
            },
            Spec {
                lat: 91.0,
                ..spec()
            },
            Spec {
                lon: f64::INFINITY,
                ..spec()
            },
        ] {
            assert!(broken.check().is_err(), "{broken:?}");
        }
    }

    #[test]
    fn scattered_points_stay_inside_the_spread() {
        let mut rng = rand::thread_rng();
        for _ in 0..1000 {
            let (lat, lon) = scatter(&mut rng, 24.86, 67.0, 3000.0);
            let d = domain::geo::haversine_distance_meters(24.86, 67.0, lat, lon);
            assert!(d <= 3000.0 * 1.01, "{d}");
        }
    }

    #[test]
    fn a_spec_travels_as_json() {
        let s = spec();
        assert_eq!(
            serde_json::from_value::<Spec>(serde_json::to_value(&s).unwrap()).unwrap(),
            s
        );
    }
}
