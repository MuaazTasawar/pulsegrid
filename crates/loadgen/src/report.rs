//! What one load generator measured, and how the results of several machines
//! are put together.
//!
//! Each machine measures latency only for the alerts it sent itself, with its
//! own monotonic clock, so clocks of different machines never meet. Every
//! machine also counts which alerts reached which of its devices, whoever sent
//! them, so the delivery ratio covers every alert and every device.
//!
//! Latency percentiles cannot be averaged. The machines send their HDR
//! histograms (V2 format, compressed, base64) and the histograms are added
//! together: the merged percentiles are exactly those of all samples.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use base64::Engine;
use hdrhistogram::serialization::{Deserializer, Serializer, V2DeflateSerializer};
use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

/// Microseconds, up to two minutes, three significant digits.
pub fn new_hist() -> Histogram<u64> {
    Histogram::new_with_bounds(1, 120_000_000, 3).expect("valid histogram bounds")
}

/// A latency histogram that travels as compressed, base64-encoded HDR V2.
#[derive(Debug, Clone, PartialEq)]
pub struct Hist(pub Histogram<u64>);

impl Default for Hist {
    fn default() -> Self {
        Self(new_hist())
    }
}

impl Hist {
    pub fn encode(&self) -> Result<String> {
        let mut bytes = Vec::new();
        V2DeflateSerializer::new()
            .serialize(&self.0, &mut bytes)
            .map_err(|e| anyhow::anyhow!("serializing a histogram: {e:?}"))?;
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn decode(text: &str) -> Result<Self> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text)
            .context("histogram is not base64")?;
        let hist: Histogram<u64> = Deserializer::new()
            .deserialize(&mut bytes.as_slice())
            .map_err(|e| anyhow::anyhow!("reading a histogram: {e:?}"))?;
        Ok(Self(hist))
    }
}

impl Serialize for Hist {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.encode().map_err(serde::ser::Error::custom)?)
    }
}

impl<'de> Deserialize<'de> for Hist {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Hist::decode(&text).map_err(serde::de::Error::custom)
    }
}

/// What happened to connections and to sending in a run with `--reconnect`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RecoveryReport {
    /// Connections that ended without the device wanting it.
    pub connections_lost: usize,
    /// Connections dropped by `--drop-per-sec`.
    pub dropped_on_purpose: usize,
    /// Tries to reconnect that failed.
    pub failed_reconnects: usize,
    /// Devices not connected, or not done with their replay, at the end.
    pub devices_down_at_end: usize,
    /// From losing the connection to having a new one.
    pub reconnect_time: Hist,
    /// From losing the connection to the end of the new one's replay: how
    /// long a device was without alerts.
    pub recovery_time: Hist,
    /// Alert frames that arrived before that replay was complete.
    pub caught_up_deliveries: u64,
    /// The longest time in which no alert was accepted in full.
    pub send_outage_secs: f64,
    /// The last alert was refused.
    pub sending_down_at_end: bool,
}

impl RecoveryReport {
    fn add(&mut self, other: &RecoveryReport) {
        self.connections_lost += other.connections_lost;
        self.dropped_on_purpose += other.dropped_on_purpose;
        self.failed_reconnects += other.failed_reconnects;
        self.devices_down_at_end += other.devices_down_at_end;
        // Same bounds everywhere, so adding cannot fail.
        for (mine, theirs) in [
            (&mut self.reconnect_time, &other.reconnect_time),
            (&mut self.recovery_time, &other.recovery_time),
        ] {
            mine.0.add(&theirs.0).expect("same bounds");
        }
        self.caught_up_deliveries += other.caught_up_deliveries;
        self.send_outage_secs = self.send_outage_secs.max(other.send_outage_secs);
        self.sending_down_at_end |= other.sending_down_at_end;
    }

    fn to_json(&self) -> Value {
        json!({
            "connections_lost": self.connections_lost,
            "dropped_on_purpose": self.dropped_on_purpose,
            "failed_reconnects": self.failed_reconnects,
            "devices_down_at_end": self.devices_down_at_end,
            "reconnect_ms": summarize(&self.reconnect_time.0),
            "recovery_ms": summarize(&self.recovery_time.0),
            "caught_up_deliveries": self.caught_up_deliveries,
            "send_outage_secs": self.send_outage_secs,
            "sending_down_at_end": self.sending_down_at_end,
        })
    }

    fn print(&self) {
        println!(
            "recovery:   {} connections lost, {} dropped on purpose, {} failed reconnect(s), {} device(s) still down",
            self.connections_lost,
            self.dropped_on_purpose,
            self.failed_reconnects,
            self.devices_down_at_end
        );
        println!(
            "            alerts could not be sent for {:.1} s{}",
            self.send_outage_secs,
            if self.sending_down_at_end {
                ", and still cannot"
            } else {
                ""
            }
        );
        print_latency("loss to reconnected", &summarize(&self.reconnect_time.0));
        print_latency("loss to caught up", &summarize(&self.recovery_time.0));
    }
}

/// What one load generator (one machine) measured in one run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MachineReport {
    /// A name for the machine (its agent URL, or "local").
    pub name: String,
    pub devices_requested: usize,
    pub devices_connected: usize,
    pub devices_failed: usize,
    /// Setup steps (registration, or ticket and connection) that were refused
    /// in a retryable way and tried again. Absent from older agents.
    #[serde(default)]
    pub setup_retries: usize,
    pub devices_per_worker: BTreeMap<String, usize>,
    /// The measured (not warm-up) alerts this machine sent.
    pub measured_alerts: Vec<Uuid>,
    pub alerts_failed: usize,
    /// For every alert that reached this machine's devices after the run
    /// started (whoever sent it): how many different devices got it.
    pub devices_reached: BTreeMap<Uuid, usize>,
    /// Second and later copies of an alert on the same device.
    pub duplicate_deliveries: u64,
    /// From this machine's first measured alert to the last alert frame it
    /// received.
    pub window_secs: f64,
    /// Latency of this machine's own measured alerts to its own devices.
    pub delivery_latency: Hist,
    /// How long `POST /alerts` took for this machine's measured alerts.
    pub post_latency: Hist,
    /// Examples of what went wrong, for the report.
    pub errors: Vec<String>,
    /// Only in a run with `--reconnect`.
    #[serde(default)]
    pub recovery: Option<RecoveryReport>,
}

/// Several machines' reports, put together.
#[derive(Debug, Clone, PartialEq)]
pub struct Combined {
    pub machines: Vec<MachineReport>,
    pub devices_requested: usize,
    pub devices_connected: usize,
    pub devices_failed: usize,
    pub setup_retries: usize,
    pub devices_per_worker: BTreeMap<String, usize>,
    pub alerts_measured: usize,
    pub alerts_failed: usize,
    pub expected_deliveries: usize,
    pub unique_deliveries: usize,
    /// Measured alerts that did not reach every connected device.
    pub alerts_incomplete: usize,
    pub duplicate_deliveries: u64,
    pub window_secs: f64,
    pub delivery_latency: Histogram<u64>,
    pub post_latency: Histogram<u64>,
    pub recovery: Option<RecoveryReport>,
}

impl Combined {
    /// Puts reports together. Every device of every machine is inside every
    /// alert's circle (all machines get the same centre and radius), so each
    /// measured alert is expected on every connected device.
    pub fn merge(machines: Vec<MachineReport>) -> Self {
        let measured: BTreeSet<Uuid> = machines
            .iter()
            .flat_map(|m| m.measured_alerts.iter().copied())
            .collect();
        let devices_connected: usize = machines.iter().map(|m| m.devices_connected).sum();
        let reached: Vec<usize> = measured
            .iter()
            .map(|id| {
                machines
                    .iter()
                    .filter_map(|m| m.devices_reached.get(id))
                    .sum()
            })
            .collect();
        let mut recovery: Option<RecoveryReport> = None;
        for r in machines.iter().filter_map(|m| m.recovery.as_ref()) {
            recovery.get_or_insert_with(Default::default).add(r);
        }
        let mut per_worker = BTreeMap::new();
        let mut delivery = new_hist();
        let mut post = new_hist();
        for m in &machines {
            for (url, n) in &m.devices_per_worker {
                *per_worker.entry(url.clone()).or_default() += n;
            }
            // Same bounds everywhere, so adding cannot fail.
            delivery.add(&m.delivery_latency.0).expect("same bounds");
            post.add(&m.post_latency.0).expect("same bounds");
        }
        Self {
            devices_requested: machines.iter().map(|m| m.devices_requested).sum(),
            devices_connected,
            devices_failed: machines.iter().map(|m| m.devices_failed).sum(),
            setup_retries: machines.iter().map(|m| m.setup_retries).sum(),
            devices_per_worker: per_worker,
            alerts_measured: measured.len(),
            alerts_failed: machines.iter().map(|m| m.alerts_failed).sum(),
            expected_deliveries: measured.len() * devices_connected,
            unique_deliveries: reached.iter().sum(),
            alerts_incomplete: reached.iter().filter(|n| **n < devices_connected).count(),
            duplicate_deliveries: machines.iter().map(|m| m.duplicate_deliveries).sum(),
            // The machines start together, so the longest window covers them all.
            window_secs: machines.iter().map(|m| m.window_secs).fold(0.0, f64::max),
            delivery_latency: delivery,
            post_latency: post,
            recovery,
            machines,
        }
    }

    pub fn delivery_ratio(&self) -> f64 {
        if self.expected_deliveries == 0 {
            0.0
        } else {
            self.unique_deliveries as f64 / self.expected_deliveries as f64
        }
    }

    pub fn deliveries_per_sec(&self) -> f64 {
        if self.window_secs > 0.0 {
            self.unique_deliveries as f64 / self.window_secs
        } else {
            0.0
        }
    }

    /// The JSON report. With one machine it has exactly the fields a
    /// single run always had, which `bench.ps1` and `bench-summary.ps1` read;
    /// with several it adds `machines`, and with `--reconnect` `recovery`.
    pub fn to_json(&self, warmup_alerts: usize, interval_ms: u64) -> Value {
        let mut report = json!({
            "devices_requested": self.devices_requested,
            "devices_connected": self.devices_connected,
            "devices_failed": self.devices_failed,
            "setup_retries": self.setup_retries,
            "devices_per_worker": self.devices_per_worker,
            "alerts_measured": self.alerts_measured,
            "alerts_failed": self.alerts_failed,
            "warmup_alerts": warmup_alerts,
            "interval_ms": interval_ms,
            "expected_deliveries": self.expected_deliveries,
            "unique_deliveries": self.unique_deliveries,
            "alerts_incomplete": self.alerts_incomplete,
            "duplicate_deliveries": self.duplicate_deliveries,
            "delivery_ratio": self.delivery_ratio(),
            "window_secs": self.window_secs,
            "deliveries_per_sec": self.deliveries_per_sec(),
            "delivery_latency_ms": summarize(&self.delivery_latency),
            "post_alerts_ms": summarize(&self.post_latency),
        });
        if let Some(recovery) = &self.recovery {
            report["recovery"] = recovery.to_json();
        }
        if self.machines.len() > 1 {
            report["machines"] = self
                .machines
                .iter()
                .map(|m| {
                    json!({
                        "name": m.name,
                        "devices_connected": m.devices_connected,
                        "devices_failed": m.devices_failed,
                        "setup_retries": m.setup_retries,
                        "alerts_measured": m.measured_alerts.len(),
                        "alerts_failed": m.alerts_failed,
                        "window_secs": m.window_secs,
                        "delivery_latency_ms": summarize(&m.delivery_latency.0),
                        "errors": m.errors,
                    })
                })
                .collect();
        }
        report
    }

    /// The text report.
    pub fn print(&self) {
        println!();
        println!("=== PulseGrid load test ===");
        if self.machines.len() > 1 {
            println!("machines:   {}", self.machines.len());
        }
        println!(
            "devices:    {} connected, {} failed (of {}), {} setup step(s) retried",
            self.devices_connected, self.devices_failed, self.devices_requested, self.setup_retries
        );
        for (url, count) in &self.devices_per_worker {
            println!("            {url}: {count}");
        }
        println!(
            "alerts:     {} measured, {} failed to send",
            self.alerts_measured, self.alerts_failed
        );
        println!(
            "deliveries: {} of {} expected ({:.2}%)",
            self.unique_deliveries,
            self.expected_deliveries,
            self.delivery_ratio() * 100.0
        );
        println!(
            "duplicates: {} (delivery is at-least-once)",
            self.duplicate_deliveries
        );
        println!(
            "rate:       {:.0} deliveries/s over {:.1} s (offered load, not a ceiling)",
            self.deliveries_per_sec(),
            self.window_secs
        );
        if let Some(recovery) = &self.recovery {
            recovery.print();
        }
        println!("latency, request sent -> frame received on the device:");
        print_latency("delivery", &summarize(&self.delivery_latency));
        print_latency("POST /alerts returns", &summarize(&self.post_latency));
        if self.machines.len() > 1 {
            println!("per machine (its own alerts to its own devices):");
            for m in &self.machines {
                print_latency(&m.name, &summarize(&m.delivery_latency.0));
                println!(
                    "  {:<22} {} devices, {} alerts sent, {} failed",
                    "",
                    m.devices_connected,
                    m.measured_alerts.len(),
                    m.alerts_failed
                );
            }
        }
        println!();
        if self.machines.len() > 1 {
            println!("Note: each machine timed only the alerts it sent, on its own clock.");
        } else {
            println!("Note: loadgen, coordinator, workers and databases share this machine.");
        }
    }
}

pub fn summarize(hist: &Histogram<u64>) -> Value {
    let ms = |us: u64| us as f64 / 1000.0;
    json!({
        "p50": ms(hist.value_at_quantile(0.50)),
        "p90": ms(hist.value_at_quantile(0.90)),
        "p99": ms(hist.value_at_quantile(0.99)),
        "p99_9": ms(hist.value_at_quantile(0.999)),
        "max": ms(hist.max()),
        "mean": hist.mean() / 1000.0,
        "samples": hist.len(),
    })
}

fn print_latency(label: &str, summary: &Value) {
    let get = |k: &str| summary[k].as_f64().unwrap_or(0.0);
    println!(
        "  {label:<22} p50 {:>8.2}  p90 {:>8.2}  p99 {:>8.2}  p99.9 {:>8.2}  max {:>8.2}  (ms)",
        get("p50"),
        get("p90"),
        get("p99"),
        get("p99_9"),
        get("max"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hist(values: &[u64]) -> Hist {
        let mut h = new_hist();
        for v in values {
            h.record(*v).unwrap();
        }
        Hist(h)
    }

    #[test]
    fn a_histogram_survives_the_trip() {
        let h = hist(&[1, 250, 3_000, 3_001, 119_000_000]);
        let back = Hist::decode(&h.encode().unwrap()).unwrap();
        assert_eq!(back.0.len(), 5);
        assert_eq!(back.0.max(), h.0.max());
        assert_eq!(back.0.value_at_quantile(0.5), h.0.value_at_quantile(0.5));
        let json = serde_json::to_string(&h).unwrap();
        assert_eq!(serde_json::from_str::<Hist>(&json).unwrap(), h);
        assert!(Hist::decode("not base64!").is_err());
        assert!(Hist::decode("aGVsbG8=").is_err());
    }

    #[test]
    fn merged_percentiles_are_those_of_all_samples() {
        // One machine is fast, the other slow: averaging their p99s would
        // say ~50 ms; the true p99 of all samples is in the slow group.
        let fast = hist(&[1_000; 99]);
        let slow = hist(&[100_000; 99]);
        let mut all = new_hist();
        all.add(&fast.0).unwrap();
        all.add(&slow.0).unwrap();
        let merged = Combined::merge(vec![
            MachineReport {
                delivery_latency: fast,
                ..Default::default()
            },
            MachineReport {
                delivery_latency: slow,
                ..Default::default()
            },
        ]);
        assert_eq!(merged.delivery_latency, all);
        assert_eq!(merged.delivery_latency.len(), 198);
        assert!(merged.delivery_latency.value_at_quantile(0.99) >= 99_000);
    }

    #[test]
    fn deliveries_are_counted_across_machines() {
        let (a1, a2, b1, old) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let warmup = Uuid::new_v4();
        let a = MachineReport {
            name: "a".into(),
            devices_requested: 10,
            devices_connected: 10,
            devices_per_worker: BTreeMap::from([("ws://w1".into(), 6), ("ws://w2".into(), 4)]),
            measured_alerts: vec![a1, a2],
            // Every alert reached all 10 of a's devices, b1 only 9; an old
            // replayed alert and a warm-up alert are not counted.
            devices_reached: BTreeMap::from([(a1, 10), (a2, 10), (b1, 9), (old, 10), (warmup, 10)]),
            window_secs: 2.0,
            recovery: Some(RecoveryReport {
                connections_lost: 6,
                recovery_time: hist(&[1_000_000; 6]),
                send_outage_secs: 1.0,
                sending_down_at_end: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let b = MachineReport {
            name: "b".into(),
            devices_requested: 6,
            devices_connected: 5,
            devices_failed: 1,
            setup_retries: 3,
            devices_per_worker: BTreeMap::from([("ws://w1".into(), 5)]),
            measured_alerts: vec![b1],
            alerts_failed: 1,
            devices_reached: BTreeMap::from([(a1, 5), (a2, 5), (b1, 5)]),
            duplicate_deliveries: 2,
            window_secs: 4.0,
            recovery: Some(RecoveryReport {
                connections_lost: 4,
                recovery_time: hist(&[2_000_000; 4]),
                send_outage_secs: 3.5,
                ..Default::default()
            }),
            ..Default::default()
        };
        let m = Combined::merge(vec![a, b]);
        assert_eq!(m.devices_connected, 15);
        assert_eq!(m.devices_failed, 1);
        assert_eq!(m.setup_retries, 3);
        assert_eq!(m.devices_per_worker["ws://w1"], 11);
        assert_eq!(m.alerts_measured, 3);
        assert_eq!(m.expected_deliveries, 45);
        assert_eq!(m.unique_deliveries, 10 + 10 + 9 + 5 + 5 + 5);
        // b1 missed one device.
        assert_eq!(m.alerts_incomplete, 1);
        assert_eq!(m.duplicate_deliveries, 2);
        assert_eq!(m.window_secs, 4.0);
        assert!((m.deliveries_per_sec() - 44.0 / 4.0).abs() < 1e-9);

        let json = m.to_json(2, 500);
        assert_eq!(json["unique_deliveries"], 44);
        assert_eq!(json["machines"].as_array().unwrap().len(), 2);
        assert_eq!(json["recovery"]["connections_lost"], 10);
        assert_eq!(json["recovery"]["recovery_ms"]["samples"], 10);
        assert_eq!(json["recovery"]["send_outage_secs"], 3.5);
        assert_eq!(json["recovery"]["sending_down_at_end"], true);
        let single = Combined::merge(vec![m.machines[0].clone()]).to_json(2, 500);
        assert!(single.get("machines").is_none());
    }

    #[test]
    fn a_machine_report_travels_as_json() {
        let r = MachineReport {
            name: "x".into(),
            measured_alerts: vec![Uuid::new_v4()],
            delivery_latency: hist(&[5, 6, 7]),
            ..Default::default()
        };
        let back: MachineReport =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }
}
