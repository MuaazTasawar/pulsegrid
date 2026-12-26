use std::sync::Arc;
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use infra::metrics::{
    Counter, CounterVec, Family, Gauge, Histogram, Registry, LATENCY_BUCKETS_SECONDS,
};

/// Buckets for the number of shards one alert targets.
const SHARD_COUNT_BUCKETS: &[f64] = &[
    1.0, 2.0, 3.0, 4.0, 6.0, 9.0, 16.0, 25.0, 49.0, 100.0, 400.0, 1600.0, 10000.0,
];

/// The route label of requests that matched no route (404s, probes for
/// paths that do not exist). Raw paths are never used as labels: anyone can
/// send any path, and every distinct value would become a new series.
pub const UNMATCHED_ROUTE: &str = "unmatched";

/// Everything the coordinator exposes on `/metrics`.
pub struct Metrics {
    pub registry: Registry,
    pub http_requests: Arc<Family<Counter>>,
    pub http_duration: Arc<Family<Histogram>>,
    pub devices_registered: Arc<Counter>,
    pub registrations_refused: Arc<CounterVec>,
    pub devices_deleted: Arc<Counter>,
    pub ws_tickets_issued: Arc<Counter>,
    pub shard_changes: Arc<Counter>,
    pub alerts_dispatched: Arc<Counter>,
    pub alerts_partial: Arc<Counter>,
    pub alerts_updated: Arc<Counter>,
    pub alerts_cancelled: Arc<Counter>,
    pub alerts_scheduled: Arc<Counter>,
    pub scheduled_alerts_sent: Arc<Counter>,
    pub alert_shards_published: Arc<Counter>,
    pub alert_shard_failures: Arc<CounterVec>,
    pub alert_dispatch_duration: Arc<Histogram>,
    pub alert_target_shards: Arc<Histogram>,
    pub admin_revocations: Arc<Counter>,
    pub retention_devices_deleted: Arc<Counter>,
    pub retention_alerts_deleted: Arc<Counter>,
    pub retention_audit_deleted: Arc<Counter>,
    pub audit_entries_written: Arc<Counter>,
    pub audit_write_failures: Arc<Counter>,
    pub operator_key_lockout: Arc<Family<Gauge>>,
    pub sso_sign_ins: Arc<CounterVec>,
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        let registry = Registry::new();
        registry
            .gauge(
                "pulsegrid_coordinator_up",
                "Coordinator process is running.",
            )
            .set(1);
        registry.register_build_info(env!("CARGO_PKG_VERSION"));
        registry.register_process_metrics();
        Arc::new(Self {
            http_requests: registry.counter_family(
                "pulsegrid_http_requests_total",
                "HTTP responses by method, route template and status class.",
                &["method", "route", "status"],
            ),
            http_duration: registry.histogram_family(
                "pulsegrid_http_request_duration_seconds",
                "Time to produce an HTTP response, by method and route template.",
                &["method", "route"],
                LATENCY_BUCKETS_SECONDS,
            ),
            devices_registered: registry
                .counter("pulsegrid_devices_registered_total", "Devices registered."),
            registrations_refused: registry.counter_vec(
                "pulsegrid_device_registrations_refused_total",
                "Device registrations refused for their enrolment key, by reason (missing, invalid).",
                "reason",
            ),
            devices_deleted: registry.counter(
                "pulsegrid_devices_deleted_total",
                "Devices deregistered by their owner or an operator.",
            ),
            ws_tickets_issued: registry.counter(
                "pulsegrid_ws_tickets_issued_total",
                "One-time WebSocket tickets issued.",
            ),
            shard_changes: registry.counter(
                "pulsegrid_shard_changes_total",
                "Location updates that moved a device to another shard.",
            ),
            alerts_dispatched: registry.counter(
                "pulsegrid_alerts_dispatched_total",
                "Alerts accepted and published.",
            ),
            alerts_partial: registry.counter(
                "pulsegrid_alerts_partial_total",
                "Alerts, updates and cancellations that failed to publish to at least one shard.",
            ),
            alerts_updated: registry.counter(
                "pulsegrid_alerts_updated_total",
                "Updates of alerts accepted and published.",
            ),
            alerts_cancelled: registry.counter(
                "pulsegrid_alerts_cancelled_total",
                "Cancellations of alerts accepted and published, repeated ones included.",
            ),
            alerts_scheduled: registry.counter(
                "pulsegrid_alerts_scheduled_total",
                "Alerts accepted to be sent at a later time.",
            ),
            scheduled_alerts_sent: registry.counter(
                "pulsegrid_scheduled_alerts_sent_total",
                "Scheduled alerts published to every shard when they were due.",
            ),
            alert_shards_published: registry.counter(
                "pulsegrid_alert_shards_published_total",
                "Shard publishes that JetStream acknowledged.",
            ),
            alert_shard_failures: registry.counter_vec(
                "pulsegrid_alert_shard_failures_total",
                "Shard publishes that failed or timed out, by shard.",
                "shard",
            ),
            alert_dispatch_duration: registry.histogram(
                "pulsegrid_alert_dispatch_duration_seconds",
                "Time from accepting an alert to publishing it to every shard.",
                LATENCY_BUCKETS_SECONDS,
            ),
            alert_target_shards: registry.histogram(
                "pulsegrid_alert_target_shards",
                "Shards one alert was routed to.",
                SHARD_COUNT_BUCKETS,
            ),
            admin_revocations: registry.counter(
                "pulsegrid_admin_revocations_total",
                "Devices revoked by an operator.",
            ),
            retention_devices_deleted: registry.counter(
                "pulsegrid_retention_devices_deleted_total",
                "Inactive devices removed by the retention sweep.",
            ),
            retention_alerts_deleted: registry.counter(
                "pulsegrid_retention_alerts_deleted_total",
                "Old alerts removed by the retention sweep.",
            ),
            retention_audit_deleted: registry.counter(
                "pulsegrid_retention_audit_entries_deleted_total",
                "Old operator audit entries removed by the retention sweep.",
            ),
            sso_sign_ins: registry.counter_vec(
                "pulsegrid_sso_sign_ins_total",
                "Dashboard sign-ins through the identity provider, by outcome (ok, choose_org, no_role, refused, unknown_state, other_browser, bad_request, provider_error).",
                "outcome",
            ),
            audit_entries_written: registry.counter(
                "pulsegrid_audit_entries_written_total",
                "Operator actions written to the audit trail.",
            ),
            audit_write_failures: registry.counter(
                "pulsegrid_audit_write_failures_total",
                "Operator actions that succeeded but could not be written to the audit trail.",
            ),
            operator_key_lockout: registry.gauge_family(
                "pulsegrid_operator_key_lockout_timestamp_seconds",
                "When an operator's last key expires (Unix time). Operators with a key that never expires are not listed.",
                &["operator"],
            ),
            registry,
        })
    }

    /// Publishes when each operator's keys run out (see
    /// [`domain::ApiKeys::lockout_times`]). The keys are fixed at startup, so
    /// this is called once.
    pub fn set_operator_key_lockouts(&self, keys: &domain::ApiKeys) {
        for (name, at) in keys.lockout_times() {
            self.operator_key_lockout.with(&[name]).set(at.timestamp());
        }
    }

    pub fn render(&self) -> String {
        self.registry.render()
    }
}

/// The route template a request matched, carried from inside the router
/// (where it is known) out to [`track_http`] (which runs around it).
#[derive(Clone)]
struct RouteLabel(String);

/// Route layer: puts the matched route template (`/alerts/{id}`, not the
/// raw path) on the response, where [`track_http`] picks it up.
pub async fn record_route(path: Option<MatchedPath>, request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if let Some(path) = path {
        response
            .extensions_mut()
            .insert(RouteLabel(path.as_str().to_string()));
    }
    response
}

/// Counts every response by method, route and status class, and records how
/// long it took. It runs outside the router, so it also sees responses that
/// never reached a route (404s, rate-limit refusals in outer layers).
pub async fn track_http(
    State(metrics): State<Arc<Metrics>>,
    request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let method = method_label(request.method());
    let response = next.run(request).await;
    let route = response
        .extensions()
        .get::<RouteLabel>()
        .map(|r| r.0.as_str())
        .unwrap_or(UNMATCHED_ROUTE)
        .to_string();
    let status = format!("{}xx", response.status().as_u16() / 100);
    metrics
        .http_duration
        .with(&[method, &route])
        .observe_duration(started.elapsed());
    metrics.http_requests.with(&[method, &route, &status]).inc();
    response
}

/// Standard methods by name; anything else is `other`, so a client cannot
/// create series by inventing methods.
fn method_label(method: &axum::http::Method) -> &'static str {
    use axum::http::Method;
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    fn app(metrics: Arc<Metrics>) -> Router {
        Router::new()
            .route("/alerts/{id}", get(|| async { "ok" }))
            .route_layer(axum::middleware::from_fn(record_route))
            .layer(axum::middleware::from_fn_with_state(metrics, track_http))
    }

    async fn call(app: &Router, method: &str, uri: &str) -> StatusCode {
        app.clone()
            .oneshot(
                HttpRequest::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn requests_are_labelled_by_route_template_not_raw_path() {
        let metrics = Metrics::new();
        let app = app(metrics.clone());
        assert_eq!(call(&app, "GET", "/alerts/1").await, StatusCode::OK);
        assert_eq!(call(&app, "GET", "/alerts/2").await, StatusCode::OK);
        assert_eq!(
            call(&app, "GET", "/no/such/path").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&app, "BREW", "/alerts/3").await,
            StatusCode::METHOD_NOT_ALLOWED
        );

        let text = metrics.render();
        assert!(text.contains(
            "pulsegrid_http_requests_total{method=\"GET\",route=\"/alerts/{id}\",status=\"2xx\"} 2\n"
        ));
        assert!(text.contains(
            "pulsegrid_http_requests_total{method=\"GET\",route=\"unmatched\",status=\"4xx\"} 1\n"
        ));
        assert!(text.contains("method=\"other\""));
        assert!(
            !text.contains("/alerts/1"),
            "raw paths must never become labels"
        );
        assert!(!text.contains("/no/such/path"));
        assert!(text.contains(
            "pulsegrid_http_request_duration_seconds_count{method=\"GET\",route=\"/alerts/{id}\"} 2\n"
        ));
    }

    #[test]
    fn build_info_and_process_metrics_are_exposed() {
        let text = Metrics::new().render();
        assert!(text.contains("pulsegrid_build_info{version=\""));
        assert!(text.contains("# TYPE process_cpu_seconds_total counter"));
        assert!(text.contains("# TYPE pulsegrid_alert_target_shards histogram"));
    }
}
