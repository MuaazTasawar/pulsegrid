//! One device's connection for the length of a run.
//!
//! Normally a connection that ends stays ended, so that a run measures a
//! system in which nothing fails. With `--reconnect` the device does what a
//! real one does: it asks for a new ticket and connects again until that
//! works, is sent what it missed, and acknowledges what it received.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use domain::{Alert, ClientMessage};
use futures_util::{SinkExt, StreamExt};
use hdrhistogram::Histogram;
use rand::Rng;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

use crate::report::{new_hist, Hist, RecoveryReport};
use crate::run::TryAgain;

pub(crate) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The pause before the second try to reconnect; it doubles up to the
/// maximum. Each pause is shortened at random by up to half, so that devices
/// that lost one worker do not come back in step.
const FIRST_PAUSE: Duration = Duration::from_millis(250);
const MAX_PAUSE: Duration = Duration::from_secs(5);
/// The longest one try may take.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// The worker pings every 25 s. A connection silent for this long is lost,
/// even if nothing said so.
const SILENCE: Duration = Duration::from_secs(60);

/// One alert frame arriving on one device's socket.
pub(crate) struct Arrival {
    pub alert_id: Uuid,
    pub device: usize,
    pub at: Instant,
}

/// What happened to the connections of this machine's devices.
pub(crate) struct Recovery {
    lost: AtomicUsize,
    dropped: AtomicUsize,
    failed_attempts: AtomicUsize,
    /// Devices that lost their connection and are not done with the replay
    /// of a new one.
    down: AtomicUsize,
    /// Microseconds from the loss to the new socket.
    reconnect: Mutex<Histogram<u64>>,
    /// Microseconds from the loss to the end of the replay.
    recover: Mutex<Histogram<u64>>,
    caught_up: AtomicU64,
}

impl Recovery {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            lost: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            failed_attempts: AtomicUsize::new(0),
            down: AtomicUsize::new(0),
            reconnect: Mutex::new(new_hist()),
            recover: Mutex::new(new_hist()),
            caught_up: AtomicU64::new(0),
        })
    }

    /// The numbers so far; what concerns sending alerts is not known here.
    pub fn report(&self) -> RecoveryReport {
        let copy = |h: &Mutex<Histogram<u64>>| Hist(h.lock().expect("histogram").clone());
        RecoveryReport {
            connections_lost: self.lost.load(Ordering::Relaxed),
            dropped_on_purpose: self.dropped.load(Ordering::Relaxed),
            failed_reconnects: self.failed_attempts.load(Ordering::Relaxed),
            devices_down_at_end: self.down.load(Ordering::Relaxed),
            reconnect_time: copy(&self.reconnect),
            recovery_time: copy(&self.recover),
            caught_up_deliveries: self.caught_up.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
}

fn record(hist: &Mutex<Histogram<u64>>, since: Instant) {
    hist.lock()
        .expect("histogram")
        .saturating_record(since.elapsed().as_micros() as u64);
}

/// A registered device and how to reach the coordinator.
#[derive(Clone)]
pub(crate) struct Device {
    pub http: reqwest::Client,
    pub base: String,
    pub idx: usize,
    pub id: Uuid,
    pub token: String,
}

impl Device {
    /// Gets a ticket and connects to the worker it names.
    pub async fn connect(&self) -> Result<(String, Socket)> {
        let ticket: Value = self
            .http
            .post(format!("{}/devices/ws-ticket", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .context("POST /devices/ws-ticket")?
            .error_for_status()
            .context("ws-ticket was refused")?
            .json()
            .await
            .context("ws-ticket response")?;
        let ws_url = ticket["ws_url"]
            .as_str()
            .ok_or(TryAgain("no worker owns this device's shard"))?
            .trim_end_matches('/')
            .to_owned();
        let ticket_value = ticket["ticket"]
            .as_str()
            .context("ws-ticket response has no ticket")?;
        let url = format!("{ws_url}/connect/{}?ticket={ticket_value}", self.id);
        let (socket, _) = tokio_tungstenite::connect_async(url.as_str())
            .await
            .context("websocket connect")?;
        Ok((ws_url, socket))
    }

    /// Connects, however long it takes.
    async fn reconnect(&self, recovery: &Recovery) -> Socket {
        let mut pause = FIRST_PAUSE;
        loop {
            if let Ok(Ok((_, socket))) = tokio::time::timeout(ATTEMPT_TIMEOUT, self.connect()).await
            {
                return socket;
            }
            recovery.failed_attempts.fetch_add(1, Ordering::Relaxed);
            let share = rand::thread_rng().gen_range(0.5..1.0);
            tokio::time::sleep(pause.mul_f64(share)).await;
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }
}

/// The acknowledgement of an alert: its id and the time of this revision.
fn ack_message(alert: &Alert) -> Message {
    let ack = ClientMessage::Ack {
        alert_id: alert.id.0,
        created_at: alert.revised_at(),
    };
    let text = serde_json::to_string(&ack).expect("an acknowledgement is always serializable");
    Message::Text(text.into())
}

fn is_replay_complete(text: &str) -> bool {
    serde_json::from_str::<Value>(text)
        .ok()
        .is_some_and(|v| v["type"] == "replay_complete")
}

/// The task that holds one device's connection.
pub(crate) struct Listener {
    pub device: Device,
    pub arrivals: mpsc::UnboundedSender<Arrival>,
    /// Told once, when the first replay is complete.
    pub ready: Option<mpsc::UnboundedSender<()>>,
    /// A message here makes the device drop its connection.
    pub drops: mpsc::Receiver<()>,
    /// Set when the device reconnects.
    pub recovery: Option<Arc<Recovery>>,
}

impl Listener {
    pub async fn run(mut self, mut socket: Socket) {
        // When the connection was lost, until the device has caught up.
        let mut lost_at: Option<Instant> = None;
        loop {
            let on_purpose = self.read(&mut socket, &mut lost_at).await;
            let ended = Instant::now();
            drop(socket);
            let Some(recovery) = self.recovery.clone() else {
                return;
            };
            if on_purpose {
                recovery.dropped.fetch_add(1, Ordering::Relaxed);
            } else {
                recovery.lost.fetch_add(1, Ordering::Relaxed);
            }
            let since = *lost_at.get_or_insert_with(|| {
                recovery.down.fetch_add(1, Ordering::Relaxed);
                ended
            });
            socket = self.device.reconnect(&recovery).await;
            record(&recovery.reconnect, since);
        }
    }

    /// Reads one connection until it ends. True if that was on purpose.
    async fn read(&mut self, socket: &mut Socket, lost_at: &mut Option<Instant>) -> bool {
        let mut replayed = false;
        // Until the replay is complete, live alerts arrive before older
        // missed ones. Acknowledging one would tell the worker that the
        // older ones are here too, so acknowledgements wait.
        let mut waiting: Option<Alert> = None;
        loop {
            let frame = tokio::select! {
                frame = tokio::time::timeout(SILENCE, socket.next()) => frame,
                Some(()) = self.drops.recv() => return true,
            };
            let frame = match frame {
                Ok(Some(Ok(frame))) => frame,
                // A quiet connection is fine in a run without reconnects.
                Err(_) if self.recovery.is_none() => continue,
                _ => return false,
            };
            match frame {
                Message::Binary(bytes) => {
                    let at = Instant::now();
                    let Ok(alert) = serde_json::from_slice::<Alert>(&bytes) else {
                        continue;
                    };
                    let recovering = lost_at.is_some() && !replayed;
                    let _ = self.arrivals.send(Arrival {
                        alert_id: alert.id.0,
                        device: self.device.idx,
                        at,
                    });
                    let Some(recovery) = &self.recovery else {
                        continue;
                    };
                    if recovering {
                        recovery.caught_up.fetch_add(1, Ordering::Relaxed);
                    }
                    if !replayed {
                        let newest = waiting.as_ref().map(Alert::revised_at);
                        if newest.is_none_or(|at| at < alert.revised_at()) {
                            waiting = Some(alert);
                        }
                    } else if socket.send(ack_message(&alert)).await.is_err() {
                        return false;
                    }
                }
                Message::Text(text) if is_replay_complete(text.as_str()) => {
                    replayed = true;
                    if let Some(ready) = self.ready.take() {
                        let _ = ready.send(());
                    }
                    if let (Some(recovery), Some(since)) = (&self.recovery, lost_at.take()) {
                        record(&recovery.recover, since);
                        recovery.down.fetch_sub(1, Ordering::Relaxed);
                    }
                    if let Some(alert) = waiting.take() {
                        if socket.send(ack_message(&alert)).await.is_err() {
                            return false;
                        }
                    }
                }
                Message::Close(_) => return false,
                _ => {}
            }
        }
    }
}
