//! The monitoring files must match the code. A Prometheus rule or a Grafana
//! panel on a metric that does not exist never fires and never complains,
//! so these tests compare them with what the services really export.
//! They need no Docker.

use std::collections::BTreeSet;
use std::path::PathBuf;

use api_coordinator::metrics::Metrics;
use fanout_worker::metrics::WorkerMetrics;
use fanout_worker::replay::ReplayMetrics;

fn repo_file(path: &str) -> String {
    let full = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|e| panic!("read {}: {e}", full.display()))
}

/// Every series name the two services export, including the `_bucket`,
/// `_sum` and `_count` series of histograms.
fn exported() -> BTreeSet<String> {
    let worker = WorkerMetrics::new();
    // The worker registers its replay metrics on the same registry at start-up.
    let _replay = ReplayMetrics::new(&worker.registry);
    let text = format!("{}{}", Metrics::new().render(), worker.render());

    let mut names = BTreeSet::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("# TYPE ") else {
            continue;
        };
        let (name, kind) = rest.split_once(' ').expect("TYPE line has a kind");
        names.insert(name.to_string());
        if kind == "histogram" {
            for suffix in ["_bucket", "_sum", "_count"] {
                names.insert(format!("{name}{suffix}"));
            }
        }
    }
    names
}

/// The metric names in a PromQL text that belong to the services: names
/// starting with `pulsegrid_` or `process_`. The backup service exports its
/// own `pulsegrid_backup_*` metrics (deploy/backup/backup.sh), so those are
/// left out.
fn referenced(promql: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut token = String::new();
    for c in promql.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_alphanumeric() || c == '_' || c == ':' {
            token.push(c);
            continue;
        }
        if (token.starts_with("pulsegrid_") || token.starts_with("process_"))
            && !token.starts_with("pulsegrid_backup_")
        {
            names.insert(std::mem::take(&mut token));
        }
        token.clear();
    }
    names
}

fn missing(used: &BTreeSet<String>) -> Vec<String> {
    let exported = exported();
    used.iter()
        .filter(|n| !exported.contains(*n))
        .cloned()
        .collect()
}

#[test]
fn every_metric_in_the_alert_rules_is_exported() {
    let rules = repo_file("deploy/prometheus/alerts.yml");
    let expressions: String = rules
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let used = referenced(&expressions);
    assert!(
        used.len() > 10,
        "expected the rules to use many PulseGrid metrics, found {used:?}"
    );
    let missing = missing(&used);
    assert!(
        missing.is_empty(),
        "alerts.yml uses metrics the services do not export: {missing:?}"
    );
}

#[test]
fn every_metric_on_the_grafana_dashboard_is_exported() {
    let dashboard: serde_json::Value =
        serde_json::from_str(&repo_file("deploy/grafana/dashboards/pulsegrid.json"))
            .expect("the dashboard is valid JSON");

    fn collect(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    match (k.as_str(), v) {
                        ("expr", serde_json::Value::String(s)) => out.push(s.clone()),
                        _ => collect(v, out),
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|v| collect(v, out)),
            _ => {}
        }
    }
    let mut expressions = Vec::new();
    collect(&dashboard, &mut expressions);
    assert!(
        expressions.len() > 20,
        "expected many panel queries, found {}",
        expressions.len()
    );

    let used = referenced(&expressions.join("\n"));
    let missing = missing(&used);
    assert!(
        missing.is_empty(),
        "the dashboard uses metrics the services do not export: {missing:?}"
    );

    // Every query must use the provisioned datasource (uid "prometheus").
    let text = dashboard.to_string();
    assert!(
        !text.contains("${DS_"),
        "the dashboard was exported for sharing externally: export it without that option"
    );
}

#[test]
fn every_alert_rule_has_a_promtool_test() {
    let names = |text: &str, key: &str| -> BTreeSet<String> {
        text.lines()
            .filter_map(|l| {
                l.trim()
                    .strip_prefix("- ")
                    .unwrap_or(l.trim())
                    .strip_prefix(key)
            })
            .map(|n| n.trim().to_string())
            .collect()
    };
    let rules = names(&repo_file("deploy/prometheus/alerts.yml"), "alert: ");
    let tested = names(
        &repo_file("deploy/prometheus/alerts_test.yml"),
        "alertname: ",
    );
    assert!(rules.len() > 20, "expected many rules, found {rules:?}");
    let untested: Vec<_> = rules.difference(&tested).collect();
    assert!(
        untested.is_empty(),
        "alert rules without a case in alerts_test.yml: {untested:?}"
    );
}

#[test]
fn the_reference_scanner_finds_names_and_ignores_the_rest() {
    let used = referenced(
        r#"sum by (le) (rate(pulsegrid_x_bucket{job="a"}[5m])) / process_cpu_seconds_total + pulsegrid_backup_last_run_success + up"#,
    );
    let expected: BTreeSet<String> = ["pulsegrid_x_bucket", "process_cpu_seconds_total"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(used, expected);
}
