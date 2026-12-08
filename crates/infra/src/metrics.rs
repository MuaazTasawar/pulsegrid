//! A tiny, dependency-free Prometheus metrics registry: counters, gauges,
//! fixed-bucket histograms, families of them with any number of labels,
//! values computed at scrape time, process metrics and build information,
//! rendered in the Prometheus text exposition format (version 0.0.4).
//!
//! Metrics are registered once at startup and then updated lock-free with
//! atomics from any thread. Metric names must match
//! `[a-zA-Z_:][a-zA-Z0-9_:]*` (checked at registration, which panics on a
//! programmer error rather than emitting an invalid exposition).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dashmap::DashMap;

/// Latency buckets in seconds, from 0.5 ms to 5 s.
pub const LATENCY_BUCKETS_SECONDS: &[f64] = &[
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];

/// Buckets for end-to-end delays in seconds, from 5 ms to 2 minutes: long
/// enough for a replay or a slow consumer, fine enough for a healthy path.
pub const LAG_BUCKETS_SECONDS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];

trait Collect: Send + Sync {
    fn kind(&self) -> &'static str;
    fn render(&self, name: &str, out: &mut String);
}

/// A metric that can be one child of a labelled [`Family`]. `labels` is the
/// already formatted label list without braces (`a="x",b="y"`), or empty.
pub trait Child: Send + Sync {
    #[doc(hidden)]
    fn kind(&self) -> &'static str;
    #[doc(hidden)]
    fn render_labelled(&self, name: &str, labels: &str, out: &mut String);
}

fn braces(labels: &str) -> String {
    if labels.is_empty() {
        String::new()
    } else {
        format!("{{{labels}}}")
    }
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' || c == ':' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
}

fn escape_label_value(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn escape_help(v: &str) -> String {
    v.replace('\\', "\\\\").replace('\n', "\\n")
}

/// A monotonically increasing counter.
#[derive(Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub fn inc(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

impl Child for Counter {
    fn kind(&self) -> &'static str {
        "counter"
    }
    fn render_labelled(&self, name: &str, labels: &str, out: &mut String) {
        let _ = writeln!(out, "{name}{} {}", braces(labels), self.get());
    }
}

impl Collect for Counter {
    fn kind(&self) -> &'static str {
        "counter"
    }
    fn render(&self, name: &str, out: &mut String) {
        self.render_labelled(name, "", out);
    }
}

/// A value that can go up and down.
#[derive(Default)]
pub struct Gauge(AtomicI64);

impl Gauge {
    pub fn set(&self, v: i64) {
        self.0.store(v, Ordering::Relaxed);
    }
    pub fn inc(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    pub fn dec(&self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
    pub fn add(&self, n: i64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }
    pub fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

impl Child for Gauge {
    fn kind(&self) -> &'static str {
        "gauge"
    }
    fn render_labelled(&self, name: &str, labels: &str, out: &mut String) {
        let _ = writeln!(out, "{name}{} {}", braces(labels), self.get());
    }
}

impl Collect for Gauge {
    fn kind(&self) -> &'static str {
        "gauge"
    }
    fn render(&self, name: &str, out: &mut String) {
        self.render_labelled(name, "", out);
    }
}

/// A family of counters distinguished by one label (for example `shard`).
/// Keep the label's cardinality bounded.
pub struct CounterVec {
    label: String,
    values: DashMap<String, AtomicU64>,
}

impl CounterVec {
    pub fn inc(&self, label_value: &str) {
        self.add(label_value, 1);
    }

    pub fn add(&self, label_value: &str, n: u64) {
        if let Some(c) = self.values.get(label_value) {
            c.fetch_add(n, Ordering::Relaxed);
            return;
        }
        self.values
            .entry(label_value.to_string())
            .or_insert_with(|| AtomicU64::new(0))
            .fetch_add(n, Ordering::Relaxed);
    }

    pub fn get(&self, label_value: &str) -> u64 {
        self.values
            .get(label_value)
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(0)
    }
}

impl Collect for CounterVec {
    fn kind(&self) -> &'static str {
        "counter"
    }
    fn render(&self, name: &str, out: &mut String) {
        let mut rows: Vec<(String, u64)> = self
            .values
            .iter()
            .map(|e| (e.key().clone(), e.value().load(Ordering::Relaxed)))
            .collect();
        rows.sort();
        for (value, count) in rows {
            let _ = writeln!(
                out,
                "{name}{{{}=\"{}\"}} {count}",
                self.label,
                escape_label_value(&value)
            );
        }
    }
}

/// A fixed-bucket histogram. Observe values in the unit of the metric
/// (seconds for latencies).
pub struct Histogram {
    bounds: Vec<f64>,
    // One slot per bound plus a final slot for values above every bound.
    buckets: Vec<AtomicU64>,
    count: AtomicU64,
    sum_micros: AtomicU64,
}

impl Histogram {
    fn new(bounds: &[f64]) -> Self {
        let mut bounds = bounds.to_vec();
        bounds.sort_by(|a, b| a.partial_cmp(b).expect("histogram bounds must not be NaN"));
        let buckets = (0..=bounds.len()).map(|_| AtomicU64::new(0)).collect();
        Self {
            bounds,
            buckets,
            count: AtomicU64::new(0),
            sum_micros: AtomicU64::new(0),
        }
    }

    pub fn observe(&self, value: f64) {
        let idx = self
            .bounds
            .iter()
            .position(|b| value <= *b)
            .unwrap_or(self.bounds.len());
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_micros
            .fetch_add((value * 1e6).max(0.0) as u64, Ordering::Relaxed);
    }

    pub fn observe_duration(&self, d: Duration) {
        self.observe(d.as_secs_f64());
    }

    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    pub fn sum(&self) -> f64 {
        self.sum_micros.load(Ordering::Relaxed) as f64 / 1e6
    }
}

impl Child for Histogram {
    fn kind(&self) -> &'static str {
        "histogram"
    }
    fn render_labelled(&self, name: &str, labels: &str, out: &mut String) {
        let prefix = if labels.is_empty() {
            String::new()
        } else {
            format!("{labels},")
        };
        let mut cumulative = 0u64;
        for (i, bound) in self.bounds.iter().enumerate() {
            cumulative += self.buckets[i].load(Ordering::Relaxed);
            let _ = writeln!(out, "{name}_bucket{{{prefix}le=\"{bound}\"}} {cumulative}");
        }
        cumulative += self.buckets[self.bounds.len()].load(Ordering::Relaxed);
        let _ = writeln!(out, "{name}_bucket{{{prefix}le=\"+Inf\"}} {cumulative}");
        let _ = writeln!(out, "{name}_sum{} {}", braces(labels), self.sum());
        let _ = writeln!(out, "{name}_count{} {}", braces(labels), self.count());
    }
}

impl Collect for Histogram {
    fn kind(&self) -> &'static str {
        "histogram"
    }
    fn render(&self, name: &str, out: &mut String) {
        self.render_labelled(name, "", out);
    }
}

/// A family of metrics of one kind, told apart by a fixed list of labels
/// (for example `method` and `route`). Every distinct combination of label
/// values becomes its own series, so keep the values bounded: route
/// templates, not raw paths; shard prefixes, not device ids.
pub struct Family<M> {
    labels: Vec<String>,
    make: Box<dyn Fn() -> M + Send + Sync>,
    children: DashMap<Vec<String>, Arc<M>>,
}

impl<M: Child + 'static> Family<M> {
    /// The child for these label values, created on first use. The values
    /// must be given in the order the labels were registered in.
    pub fn with(&self, values: &[&str]) -> Arc<M> {
        assert_eq!(
            values.len(),
            self.labels.len(),
            "expected {} label values, got {}",
            self.labels.len(),
            values.len()
        );
        let key: Vec<String> = values.iter().map(|v| v.to_string()).collect();
        if let Some(child) = self.children.get(&key) {
            return child.clone();
        }
        self.children
            .entry(key)
            .or_insert_with(|| Arc::new((self.make)()))
            .clone()
    }
}

impl<M: Child + 'static> Collect for Family<M> {
    fn kind(&self) -> &'static str {
        // Every child has the same kind; build a throwaway one to ask.
        (self.make)().kind()
    }
    fn render(&self, name: &str, out: &mut String) {
        let mut rows: Vec<(Vec<String>, Arc<M>)> = self
            .children
            .iter()
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        for (values, child) in rows {
            let labels = self
                .labels
                .iter()
                .zip(&values)
                .map(|(k, v)| format!("{k}=\"{}\"", escape_label_value(v)))
                .collect::<Vec<_>>()
                .join(",");
            child.render_labelled(name, &labels, out);
        }
    }
}

/// A value computed when the metrics are scraped (for example from
/// `/proc`). Nothing is written when the function returns `None`.
struct FnMetric {
    kind: &'static str,
    value: Box<dyn Fn() -> Option<f64> + Send + Sync>,
}

impl Collect for FnMetric {
    fn kind(&self) -> &'static str {
        self.kind
    }
    fn render(&self, name: &str, out: &mut String) {
        if let Some(v) = (self.value)() {
            let _ = writeln!(out, "{name} {v}");
        }
    }
}

struct Entry {
    name: String,
    help: String,
    collector: Arc<dyn Collect>,
}

/// Holds every registered metric and renders them.
#[derive(Clone, Default)]
pub struct Registry {
    entries: Arc<Mutex<Vec<Entry>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    fn register<T: Collect + 'static>(&self, name: &str, help: &str, collector: Arc<T>) -> Arc<T> {
        assert!(valid_name(name), "invalid metric name: {name}");
        let mut entries = self.entries.lock().expect("metrics registry poisoned");
        assert!(
            !entries.iter().any(|e| e.name == name),
            "metric registered twice: {name}"
        );
        entries.push(Entry {
            name: name.to_string(),
            help: help.to_string(),
            collector: collector.clone(),
        });
        collector
    }

    pub fn counter(&self, name: &str, help: &str) -> Arc<Counter> {
        self.register(name, help, Arc::new(Counter::default()))
    }

    pub fn gauge(&self, name: &str, help: &str) -> Arc<Gauge> {
        self.register(name, help, Arc::new(Gauge::default()))
    }

    pub fn counter_vec(&self, name: &str, help: &str, label: &str) -> Arc<CounterVec> {
        assert!(valid_name(label), "invalid label name: {label}");
        self.register(
            name,
            help,
            Arc::new(CounterVec {
                label: label.to_string(),
                values: DashMap::new(),
            }),
        )
    }

    pub fn histogram(&self, name: &str, help: &str, bounds: &[f64]) -> Arc<Histogram> {
        self.register(name, help, Arc::new(Histogram::new(bounds)))
    }

    fn family<M: Child + 'static>(
        &self,
        name: &str,
        help: &str,
        labels: &[&str],
        make: impl Fn() -> M + Send + Sync + 'static,
    ) -> Arc<Family<M>> {
        assert!(!labels.is_empty(), "a family needs at least one label");
        for l in labels {
            assert!(
                valid_name(l) && !l.starts_with("__") && *l != "le",
                "invalid label name: {l}"
            );
        }
        self.register(
            name,
            help,
            Arc::new(Family {
                labels: labels.iter().map(|l| l.to_string()).collect(),
                make: Box::new(make),
                children: DashMap::new(),
            }),
        )
    }

    pub fn counter_family(&self, name: &str, help: &str, labels: &[&str]) -> Arc<Family<Counter>> {
        self.family(name, help, labels, Counter::default)
    }

    pub fn gauge_family(&self, name: &str, help: &str, labels: &[&str]) -> Arc<Family<Gauge>> {
        self.family(name, help, labels, Gauge::default)
    }

    pub fn histogram_family(
        &self,
        name: &str,
        help: &str,
        labels: &[&str],
        bounds: &'static [f64],
    ) -> Arc<Family<Histogram>> {
        self.family(name, help, labels, move || Histogram::new(bounds))
    }

    /// A gauge whose value is computed at scrape time.
    pub fn gauge_fn(
        &self,
        name: &str,
        help: &str,
        value: impl Fn() -> Option<f64> + Send + Sync + 'static,
    ) {
        self.register(
            name,
            help,
            Arc::new(FnMetric {
                kind: "gauge",
                value: Box::new(value),
            }),
        );
    }

    /// A counter whose value is computed at scrape time (it must only grow).
    pub fn counter_fn(
        &self,
        name: &str,
        help: &str,
        value: impl Fn() -> Option<f64> + Send + Sync + 'static,
    ) {
        self.register(
            name,
            help,
            Arc::new(FnMetric {
                kind: "counter",
                value: Box::new(value),
            }),
        );
    }

    /// The standard `process_*` metrics: start time everywhere; CPU time,
    /// resident memory, open file descriptors and threads on Linux, read
    /// from `/proc/self` at scrape time. On other systems those four are
    /// left out (their HELP and TYPE lines are still written).
    pub fn register_process_metrics(&self) {
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        self.gauge_fn(
            "process_start_time_seconds",
            "Start time of the process since the Unix epoch, in seconds.",
            move || Some(started),
        );
        self.counter_fn(
            "process_cpu_seconds_total",
            "User and system CPU time spent, in seconds.",
            process::cpu_seconds,
        );
        self.gauge_fn(
            "process_resident_memory_bytes",
            "Resident memory size, in bytes.",
            process::resident_memory_bytes,
        );
        self.gauge_fn(
            "process_open_fds",
            "Open file descriptors (sockets included).",
            process::open_fds,
        );
        self.gauge_fn(
            "process_threads",
            "Operating system threads of the process.",
            process::threads,
        );
    }

    /// `pulsegrid_build_info{version, commit} 1`. The commit is taken from
    /// the `PULSEGRID_COMMIT` environment variable at compile time (the
    /// Dockerfile passes it in), or `unknown`.
    pub fn register_build_info(&self, version: &str) {
        let commit = option_env!("PULSEGRID_COMMIT")
            .filter(|c| !c.is_empty())
            .unwrap_or("unknown");
        self.gauge_family(
            "pulsegrid_build_info",
            "Version and commit of the running binary (always 1).",
            &["version", "commit"],
        )
        .with(&[version, commit])
        .set(1);
    }

    /// Renders every metric in the Prometheus text format.
    pub fn render(&self) -> String {
        let entries = self.entries.lock().expect("metrics registry poisoned");
        let mut out = String::new();
        for e in entries.iter() {
            let _ = writeln!(out, "# HELP {} {}", e.name, escape_help(&e.help));
            let _ = writeln!(out, "# TYPE {} {}", e.name, e.collector.kind());
            e.collector.render(&e.name, &mut out);
        }
        out
    }
}

/// Readers for `/proc/self`. The parsers are plain functions of the file
/// contents so they can be tested anywhere; only the readers are Linux-only.
pub mod process {
    /// `/proc` reports CPU time in clock ticks of `USER_HZ`, which the Linux
    /// ABI fixes at 100 on every mainstream architecture.
    pub const USER_HZ: f64 = 100.0;

    /// User plus system CPU seconds from the contents of `/proc/self/stat`.
    /// The command name (field 2) may contain spaces and parentheses, so the
    /// fields are counted from the last `)`.
    pub fn parse_cpu_seconds(stat: &str, ticks_per_second: f64) -> Option<f64> {
        let after = &stat[stat.rfind(')')? + 1..];
        let fields: Vec<&str> = after.split_whitespace().collect();
        // after the name: state is field 3, utime field 14, stime field 15
        let utime: f64 = fields.get(14 - 3)?.parse().ok()?;
        let stime: f64 = fields.get(15 - 3)?.parse().ok()?;
        Some((utime + stime) / ticks_per_second)
    }

    /// The number after `key` in `/proc/self/status` (for example
    /// `VmRSS:` in kB, or `Threads:`).
    pub fn parse_status_value(status: &str, key: &str) -> Option<f64> {
        status
            .lines()
            .find(|l| l.starts_with(key))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    #[cfg(target_os = "linux")]
    pub fn cpu_seconds() -> Option<f64> {
        parse_cpu_seconds(&std::fs::read_to_string("/proc/self/stat").ok()?, USER_HZ)
    }

    #[cfg(target_os = "linux")]
    pub fn resident_memory_bytes() -> Option<f64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        parse_status_value(&status, "VmRSS:").map(|kb| kb * 1024.0)
    }

    #[cfg(target_os = "linux")]
    pub fn threads() -> Option<f64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        parse_status_value(&status, "Threads:")
    }

    #[cfg(target_os = "linux")]
    pub fn open_fds() -> Option<f64> {
        Some(std::fs::read_dir("/proc/self/fd").ok()?.count() as f64)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn cpu_seconds() -> Option<f64> {
        None
    }

    #[cfg(not(target_os = "linux"))]
    pub fn resident_memory_bytes() -> Option<f64> {
        None
    }

    #[cfg(not(target_os = "linux"))]
    pub fn threads() -> Option<f64> {
        None
    }

    #[cfg(not(target_os = "linux"))]
    pub fn open_fds() -> Option<f64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_and_gauges_render() {
        let r = Registry::new();
        let c = r.counter("pulsegrid_alerts_total", "Alerts dispatched.");
        let g = r.gauge("pulsegrid_ws_connections_current", "Open sockets.");
        c.inc();
        c.add(4);
        g.set(10);
        g.dec();
        g.add(-2);
        assert_eq!(c.get(), 5);
        assert_eq!(g.get(), 7);

        let text = r.render();
        assert!(text.contains("# HELP pulsegrid_alerts_total Alerts dispatched.\n"));
        assert!(text.contains("# TYPE pulsegrid_alerts_total counter\n"));
        assert!(text.contains("pulsegrid_alerts_total 5\n"));
        assert!(text.contains("# TYPE pulsegrid_ws_connections_current gauge\n"));
        assert!(text.contains("pulsegrid_ws_connections_current 7\n"));
    }

    #[test]
    fn counter_vec_is_sorted_and_escaped() {
        let r = Registry::new();
        let v = r.counter_vec("pulsegrid_delivered_total", "Per shard.", "shard");
        v.inc("tkrw");
        v.add("tkrt", 3);
        v.inc("tkrt");
        v.inc("we\"ird\\\nvalue");
        assert_eq!(v.get("tkrt"), 4);
        assert_eq!(v.get("missing"), 0);

        let text = r.render();
        let a = text.find("shard=\"tkrt\"} 4").expect("tkrt row");
        let b = text.find("shard=\"tkrw\"} 1").expect("tkrw row");
        assert!(a < b, "rows must be sorted by label value");
        assert!(text.contains(r#"shard="we\"ird\\\nvalue"} 1"#));
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let r = Registry::new();
        let h = r.histogram(
            "pulsegrid_broadcast_seconds",
            "Broadcast time.",
            &[0.01, 0.1, 1.0],
        );
        h.observe(0.005); // <= 0.01
        h.observe(0.05); //  <= 0.1
        h.observe(0.05); //  <= 0.1
        h.observe(5.0); //   > every bound
        h.observe_duration(Duration::from_millis(500)); // <= 1.0
        assert_eq!(h.count(), 5);
        assert!((h.sum() - 5.605).abs() < 1e-6);

        let text = r.render();
        assert!(text.contains("pulsegrid_broadcast_seconds_bucket{le=\"0.01\"} 1\n"));
        assert!(text.contains("pulsegrid_broadcast_seconds_bucket{le=\"0.1\"} 3\n"));
        assert!(text.contains("pulsegrid_broadcast_seconds_bucket{le=\"1\"} 4\n"));
        assert!(text.contains("pulsegrid_broadcast_seconds_bucket{le=\"+Inf\"} 5\n"));
        assert!(text.contains("pulsegrid_broadcast_seconds_count 5\n"));
        assert!(text.contains("# TYPE pulsegrid_broadcast_seconds histogram\n"));
    }

    #[test]
    fn counters_are_safe_across_threads() {
        let r = Registry::new();
        let c = r.counter("c_total", "c");
        let v = r.counter_vec("v_total", "v", "k");
        let h = r.histogram("h_seconds", "h", LATENCY_BUCKETS_SECONDS);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (c, v, h) = (c.clone(), v.clone(), h.clone());
                std::thread::spawn(move || {
                    for _ in 0..1_000 {
                        c.inc();
                        v.inc("same");
                        h.observe(0.002);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(c.get(), 8_000);
        assert_eq!(v.get("same"), 8_000);
        assert_eq!(h.count(), 8_000);
    }

    #[test]
    #[should_panic(expected = "invalid metric name")]
    fn rejects_invalid_names() {
        Registry::new().counter("9-bad name", "x");
    }

    #[test]
    #[should_panic(expected = "registered twice")]
    fn rejects_duplicate_names() {
        let r = Registry::new();
        r.counter("dup_total", "a");
        r.counter("dup_total", "b");
    }

    #[test]
    fn families_render_every_label_sorted_and_escaped() {
        let r = Registry::new();
        let c = r.counter_family("req_total", "Requests.", &["method", "route"]);
        c.with(&["POST", "/alerts"]).inc();
        c.with(&["GET", "/alerts/{id}"]).add(2);
        c.with(&["GET", "/alerts/{id}"]).inc();
        c.with(&["GET", "we\"ird"]).inc();
        let g = r.gauge_family("conn", "Connections.", &["shard"]);
        g.with(&["tkrt"]).inc();
        g.with(&["tkrt"]).inc();
        g.with(&["tkrt"]).dec();

        let text = r.render();
        assert!(text.contains("# TYPE req_total counter\n"));
        assert!(text.contains("req_total{method=\"GET\",route=\"/alerts/{id}\"} 3\n"));
        assert!(text.contains("req_total{method=\"POST\",route=\"/alerts\"} 1\n"));
        assert!(text.contains(r#"req_total{method="GET",route="we\"ird"} 1"#));
        let get = text.find("method=\"GET\",route=\"/alerts").unwrap();
        let post = text.find("method=\"POST\"").unwrap();
        assert!(get < post, "series must be sorted by label values");
        assert!(text.contains("# TYPE conn gauge\nconn{shard=\"tkrt\"} 1\n"));
    }

    #[test]
    fn histogram_family_puts_le_after_the_labels() {
        let r = Registry::new();
        let h = r.histogram_family("lat_seconds", "Latency.", &["route"], &[0.1, 1.0]);
        h.with(&["/a"]).observe(0.05);
        h.with(&["/a"]).observe(0.5);
        let text = r.render();
        assert!(text.contains("# TYPE lat_seconds histogram\n"));
        assert!(text.contains("lat_seconds_bucket{route=\"/a\",le=\"0.1\"} 1\n"));
        assert!(text.contains("lat_seconds_bucket{route=\"/a\",le=\"1\"} 2\n"));
        assert!(text.contains("lat_seconds_bucket{route=\"/a\",le=\"+Inf\"} 2\n"));
        assert!(text.contains("lat_seconds_count{route=\"/a\"} 2\n"));
        assert!(text.contains("lat_seconds_sum{route=\"/a\"} 0.55\n"));
    }

    #[test]
    #[should_panic(expected = "expected 2 label values")]
    fn family_rejects_the_wrong_number_of_values() {
        Registry::new()
            .counter_family("x_total", "x", &["a", "b"])
            .with(&["only one"]);
    }

    #[test]
    #[should_panic(expected = "invalid label name")]
    fn family_rejects_reserved_label_names() {
        Registry::new().histogram_family("h", "h", &["le"], LATENCY_BUCKETS_SECONDS);
    }

    #[test]
    fn fn_metrics_are_computed_at_scrape_time_and_skipped_when_absent() {
        let r = Registry::new();
        let value = Arc::new(AtomicU64::new(1));
        let v = value.clone();
        r.gauge_fn("live", "Live value.", move || {
            Some(v.load(Ordering::Relaxed) as f64)
        });
        r.counter_fn("absent_total", "Not available here.", || None);
        assert!(r.render().contains("live 1\n"));
        value.store(7, Ordering::Relaxed);
        let text = r.render();
        assert!(text.contains("live 7\n"));
        assert!(text.contains("# TYPE absent_total counter\n"));
        assert!(!text.contains("\nabsent_total "));
    }

    #[test]
    fn build_info_and_process_metrics_register() {
        let r = Registry::new();
        r.register_build_info("1.2.3");
        r.register_process_metrics();
        let text = r.render();
        assert!(text.contains("pulsegrid_build_info{version=\"1.2.3\",commit=\""));
        assert!(text.contains("# TYPE process_cpu_seconds_total counter\n"));
        assert!(text.contains("process_start_time_seconds "));
        if cfg!(target_os = "linux") {
            assert!(text.contains("process_resident_memory_bytes "));
            assert!(text.contains("process_open_fds "));
        }
    }

    #[test]
    fn proc_parsers_read_the_kernel_formats() {
        // The command name contains a space and a parenthesis on purpose.
        let stat = "4242 (fanout worker)) S 1 4242 4242 0 -1 4194560 1000 0 0 0 250 50 0 0 20 0 9 0 100 2000000 500";
        assert_eq!(process::parse_cpu_seconds(stat, 100.0), Some(3.0));
        assert_eq!(process::parse_cpu_seconds("garbage", 100.0), None);

        let status = "Name:\tfanout-worker\nVmRSS:\t   20480 kB\nThreads:\t9\n";
        assert_eq!(process::parse_status_value(status, "VmRSS:"), Some(20480.0));
        assert_eq!(process::parse_status_value(status, "Threads:"), Some(9.0));
        assert_eq!(process::parse_status_value(status, "VmSwap:"), None);
    }
}
